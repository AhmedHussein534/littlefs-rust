/* Fixture generator: compile against the upstream littlefs v1.7.2 sources. */
#include "lfs.h"
#include <stdio.h>
#include <string.h>

enum { BLOCK_SIZE = 512, BLOCK_COUNT = 16 };
static unsigned char image[BLOCK_SIZE * BLOCK_COUNT];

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
    const unsigned char *src = buffer;
    (void)c;
    if (b >= BLOCK_COUNT || off > BLOCK_SIZE || size > BLOCK_SIZE - off)
        return LFS_ERR_IO;
    for (lfs_size_t i = 0; i < size; i++) image[b * BLOCK_SIZE + off + i] &= src[i];
    return 0;
}

static int erase(const struct lfs_config *c, lfs_block_t b) {
    (void)c;
    if (b >= BLOCK_COUNT) return LFS_ERR_IO;
    memset(image + b * BLOCK_SIZE, 0xff, BLOCK_SIZE);
    return 0;
}

static int sync_device(const struct lfs_config *c) { (void)c; return 0; }

int main(int argc, char **argv) {
    if (argc != 2 || LFS_VERSION != 0x00010007) return 1;
    struct lfs_config cfg = {
        .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
        .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
        .block_count = BLOCK_COUNT, .lookahead = 32,
    };
    memset(image, 0xff, sizeof image);
    lfs_t lfs;
    lfs_file_t file;
    unsigned char large[2000];
    for (size_t i = 0; i < sizeof large; i++) large[i] = (unsigned char)(i * 37 + 11);
    if (lfs_format(&lfs, &cfg) || lfs_mount(&lfs, &cfg)
            || lfs_mkdir(&lfs, "dir")
            || lfs_file_open(&lfs, &file, "alpha", LFS_O_WRONLY | LFS_O_CREAT)
            || lfs_file_write(&lfs, &file, "v1-data", 7) != 7
            || lfs_file_close(&lfs, &file)
            || lfs_file_open(&lfs, &file, "dir/nested", LFS_O_WRONLY | LFS_O_CREAT)
            || lfs_file_write(&lfs, &file, "nested", 6) != 6
            || lfs_file_close(&lfs, &file)
            || lfs_file_open(&lfs, &file, "large", LFS_O_WRONLY | LFS_O_CREAT)
            || lfs_file_write(&lfs, &file, large, sizeof large) != sizeof large
            || lfs_file_close(&lfs, &file) || lfs_unmount(&lfs)) return 2;
    FILE *f = fopen(argv[1], "wb");
    if (!f) return 3;
    size_t written = fwrite(image, 1, sizeof image, f);
    if (fclose(f) || written != sizeof image) return 4;
    return 0;
}
