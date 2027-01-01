/* File-read oracle: compile against upstream littlefs v1.7.2. */
#include "lfs.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#if LFS_VERSION != 0x00010007
#error "This oracle requires littlefs v1.7"
#endif

enum { BLOCK_SIZE = 512, BLOCK_COUNT = 16 };
static unsigned char image[BLOCK_SIZE * BLOCK_COUNT];
static unsigned char data[4096];

static int rd(const struct lfs_config *c, lfs_block_t b, lfs_off_t off,
        void *buffer, lfs_size_t size) {
    (void)c;
    if (b >= BLOCK_COUNT || off > BLOCK_SIZE || size > BLOCK_SIZE - off)
        return LFS_ERR_IO;
    memcpy(buffer, image + b * BLOCK_SIZE + off, size);
    return 0;
}
static int prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t off,
        const void *buffer, lfs_size_t size) {
    (void)c; (void)b; (void)off; (void)buffer; (void)size;
    return LFS_ERR_IO;
}
static int erase(const struct lfs_config *c, lfs_block_t b) {
    (void)c; (void)b;
    return LFS_ERR_IO;
}
static int sync_device(const struct lfs_config *c) { (void)c; return 0; }

int main(int argc, char **argv) {
    if (argc != 4) return 1;
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    if (fread(image, 1, sizeof image, stdin) != sizeof image) return 2;
    unsigned long offset = strtoul(argv[2], NULL, 10);
    unsigned long count = strtoul(argv[3], NULL, 10);
    if (count > sizeof data || offset > LFS_FILE_MAX) return 3;
    struct lfs_config cfg = {
        .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
        .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
        .block_count = BLOCK_COUNT, .lookahead = 32,
    };
    lfs_t lfs;
    lfs_file_t file;
    if (lfs_mount(&lfs, &cfg)
            || lfs_file_open(&lfs, &file, argv[1], LFS_O_RDONLY)
            || lfs_file_seek(&lfs, &file, (lfs_soff_t)offset, LFS_SEEK_SET) < 0)
        return 4;
    lfs_ssize_t n = lfs_file_read(&lfs, &file, data, (lfs_size_t)count);
    if (n < 0 || fwrite(data, 1, (size_t)n, stdout) != (size_t)n
            || lfs_file_close(&lfs, &file) || lfs_unmount(&lfs)) return 5;
    return 0;
}
