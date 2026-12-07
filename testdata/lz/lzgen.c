/* Generates the LZ fixtures in this directory with spice-common's own
 * lz_encode, and the expected .bgra output with its lz_decode (top-down,
 * BGRA, alpha forced to 0xff for opaque types), mirroring canvas_get_lz.
 *
 * Build (paths relative to a spice-research checkout; config.h may be empty,
 * and spice_backtrace needs a stub: void spice_backtrace(void){}):
 *   gcc -I. -Ispice-common -Ispice-common/common -Ispice-protocol $(pkg-config --cflags glib-2.0) \
 *       lzgen.c stub.c spice-common/common/lz.c spice-common/common/log.c $(pkg-config --libs glib-2.0)
 *   ./a.out testdata/lz
 */
