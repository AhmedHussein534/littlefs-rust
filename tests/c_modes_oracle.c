/* Mount-count oracle for the unpatched littlefs v2.9.3 sources. */
#include "lfs.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#if LFS_VERSION != 0x00020009
#error "This oracle requires littlefs v2.9"
#endif

enum { BLOCK_SIZE = 512, PHYSICAL_BLOCKS = 32 };
static unsigned char image[BLOCK_SIZE * PHYSICAL_BLOCKS];
static unsigned char read_buffer[64], prog_buffer[64], lookahead_buffer[8];

static int rd(const struct lfs_config *c, lfs_block_t b, lfs_off_t off,
        void *buffer, lfs_size_t size) {
    (void)c;
    if (b >= PHYSICAL_BLOCKS || off > BLOCK_SIZE || size > BLOCK_SIZE - off)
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

static int sync_device(const struct lfs_config *c) {
    (void)c;
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
#endif
    if (fread(image, 1, sizeof image, stdin) != sizeof image) return 3;
    struct lfs_config cfg = {
        .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
        .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
        .block_count = (lfs_size_t)strtoul(argv[1], NULL, 10),
        .block_cycles = -1, .cache_size = 64, .lookahead_size = 8,
        .read_buffer = read_buffer, .prog_buffer = prog_buffer,
        .lookahead_buffer = lookahead_buffer,
    };
    lfs_t lfs;
    int result = lfs_mount(&lfs, &cfg);
    unsigned long count = result ? 0 : (unsigned long)lfs.block_count;
    if (!result && lfs_unmount(&lfs)) return 4;
    printf("%d %lu\n", result, count);
    return 0;
}
