/* Test-only upstream C reader, built with LFS_READONLY, LFS_NO_MALLOC and
 * LFS_MULTIVERSION. Compile this file and lfs_util.c, not a second lfs.c. */
#include "c_oracle/littlefs/lfs.c"
#include <stdio.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#if !defined(LFS_READONLY) || !defined(LFS_NO_MALLOC) || !defined(LFS_MULTIVERSION)
#error "This test requires the combined C modes"
#endif

enum { BLOCK_SIZE = 512, BLOCK_COUNT = 16 };
static unsigned char image[BLOCK_SIZE * BLOCK_COUNT];
static unsigned char read_buffer[64], prog_buffer[64], lookahead[8], file_buffer[64];

static int rd(const struct lfs_config *cfg, lfs_block_t block, lfs_off_t off,
        void *buffer, lfs_size_t size) {
    (void)cfg;
    if (block >= BLOCK_COUNT || off > BLOCK_SIZE || size > BLOCK_SIZE - off)
        return LFS_ERR_IO;
    memcpy(buffer, image + block * BLOCK_SIZE + off, size);
    return 0;
}

int main(void) {
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    if (fread(image, 1, sizeof image, stdin) != sizeof image) return 1;
    struct lfs_config cfg = {
        .read = rd,
        .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
        .block_count = BLOCK_COUNT, .block_cycles = -1,
        .cache_size = 64, .lookahead_size = 8,
        .read_buffer = read_buffer, .prog_buffer = prog_buffer,
        .lookahead_buffer = lookahead,
    };
    lfs_t lfs;
    lfs_file_t file;
    if (lfs_mount(&lfs, &cfg)) return 2;
    struct lfs_file_config missing_cfg = {0};
    int missing = lfs_file_opencfg(&lfs, &file, "/dir/data", LFS_O_RDONLY, &missing_cfg);
    if (missing != LFS_ERR_NOMEM) return 3;
    struct lfs_file_config file_cfg = {.buffer = file_buffer};
    if (lfs_file_opencfg(&lfs, &file, "/dir/data", LFS_O_RDONLY, &file_cfg)) return 4;
    unsigned char data[16];
    lfs_ssize_t n = lfs_file_read(&lfs, &file, data, sizeof data);
    if (n < 0 || lfs_file_close(&lfs, &file) || lfs_unmount(&lfs)) return 5;
    if (fwrite(data, 1, (size_t)n, stdout) != (size_t)n) return 6;
    return 0;
}
