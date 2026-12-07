#!/usr/bin/env python3
"""Opus test vectors encoded and decoded by libopus.

Encodes synthetic 48 kHz stereo signals the way spice-server does
(snd_codec.c: opus_encoder_create(48000, 2, OPUS_APPLICATION_AUDIO),
default settings, 480-sample / 10 ms frames), then decodes the packets
with libopus' opus_decode (48 kHz, 2 channels) for the reference PCM.

Output, per vector NAME:
  NAME.pkts  packets, each as a u16 little-endian length then the bytes
  NAME.pcm   reference decode, s16le interleaved stereo

Requires python3 with numpy and libopus.so.0. Run from anywhere:
  python3 testdata/opus/gen.py
"""
import ctypes
import os
import struct

import numpy as np

FS = 48000
FRAME = 480
PACKETS = 20  # 200 ms per vector
OUT = os.path.dirname(os.path.abspath(__file__))

lib = ctypes.CDLL('libopus.so.0')
lib.opus_encoder_create.restype = ctypes.c_void_p
lib.opus_decoder_create.restype = ctypes.c_void_p
APPLICATION_VOIP = 2048
APPLICATION_AUDIO = 2049
SET_BITRATE = 4002


def music(n):
    """A chord with vibrato and decaying noise bursts (CELT at 48 kHz)."""
    rng = np.random.default_rng(1)
    t = np.arange(n) / FS
    left = (0.25 * np.sin(2 * np.pi * 220 * t) * (1 + 0.3 * np.sin(2 * np.pi * 3 * t))
            + 0.15 * np.sin(2 * np.pi * 277.2 * t) + 0.12 * np.sin(2 * np.pi * 329.6 * t)
            + 0.08 * np.sin(2 * np.pi * 440 * t + np.sin(2 * np.pi * 5 * t))
            + 0.15 * (rng.random(n) - 0.5) * np.exp(-20 * np.mod(t, 0.1)))
    right = (0.2 * np.sin(2 * np.pi * 220.5 * t) + 0.15 * np.sin(2 * np.pi * 330 * t)
             + 0.1 * np.sin(2 * np.pi * 554 * t)
             + 0.15 * (rng.random(n) - 0.5) * np.exp(-20 * np.mod(t + 0.05, 0.1)))
    return np.stack([left, right], 1)


def speech(n):
    """A pitch-varying glottal pulse train through three formants."""
    t = np.arange(n) / FS
    f0 = 120 + 30 * np.sin(2 * np.pi * 4 * t)
    phase = np.cumsum(f0) / FS
    x = np.zeros(n)
    x[1:][np.diff(np.floor(phase)) > 0] = 1.0
    for f, bw in [(700, 130), (1220, 70), (2600, 160)]:
        r = np.exp(-np.pi * bw / FS)
        a1, a2 = -2 * r * np.cos(2 * np.pi * f / FS), r * r
        y = np.zeros(n)
        y1 = y2 = 0.0
        for i in range(n):
            v = x[i] - a1 * y1 - a2 * y2
            y[i] = v
            y2, y1 = y1, v
        x = y
    s = 0.4 * x / np.max(np.abs(x))
    return np.stack([s, 0.9 * s], 1)


def encode(pcm, application, bitrate):
    err = ctypes.c_int()
    enc = ctypes.c_void_p(lib.opus_encoder_create(FS, 2, application, ctypes.byref(err)))
    assert err.value == 0
    if bitrate:
        assert lib.opus_encoder_ctl(enc, SET_BITRATE, ctypes.c_int(bitrate)) == 0
    buf = ctypes.create_string_buffer(4000)
    packets = []
    for i in range(len(pcm) // (2 * FRAME)):
        frame = np.ascontiguousarray(pcm[i * 2 * FRAME:(i + 1) * 2 * FRAME])
        n = lib.opus_encode(enc, frame.ctypes.data_as(ctypes.c_void_p), FRAME, buf, 4000)
        assert n > 0
        packets.append(buf.raw[:n])
    lib.opus_encoder_destroy(enc)
    return packets


def decode(packets):
    err = ctypes.c_int()
    dec = ctypes.c_void_p(lib.opus_decoder_create(FS, 2, ctypes.byref(err)))
    assert err.value == 0
    out = np.zeros(5760 * 2, '<i2')
    pcm = []
    for p in packets:
        n = lib.opus_decode(dec, p, len(p), out.ctypes.data_as(ctypes.c_void_p), 5760, 0)
        assert n > 0
        pcm.append(out[:2 * n].copy())
    lib.opus_decoder_destroy(dec)
    return np.concatenate(pcm)


def write(name, signal, application=APPLICATION_AUDIO, bitrate=0):
    pcm = np.clip(signal * 32767, -32768, 32767).astype('<i2').reshape(-1)
    packets = encode(pcm, application, bitrate)[:PACKETS]
    with open(os.path.join(OUT, name + '.pkts'), 'wb') as f:
        for p in packets:
            f.write(struct.pack('<H', len(p)) + p)
    decode(packets).tofile(os.path.join(OUT, name + '.pcm'))


n = FS  # encode 1 s, keep the first PACKETS packets
write('music_celt', music(n))  # spice-server defaults: CELT-only
write('speech_hybrid', speech(n), APPLICATION_VOIP, 24000)
write('speech_silk', speech(n), APPLICATION_VOIP, 12000)
