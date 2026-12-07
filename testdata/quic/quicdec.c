/* Reference QUIC decoder used to produce test{2,3,4}.bgra: runs
 * spice-common's quic_decode (RGB16/RGB24 as RGB32, RGBA, GRAY) and writes the
 * raw output to stdout; the fixtures are that output converted to BGRA with
 * alpha 0xff for opaque types and gray replicated into B, G and R.
 * Build like testdata/lz/lzgen.c, with spice-common/common/quic.c.
 */
