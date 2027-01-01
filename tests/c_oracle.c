/* Optional interoperability oracle. Compile against upstream littlefs v2.9.3. */
#include "lfs.h"
#include <stdio.h>
#include <string.h>

#ifndef ORACLE_BLOCK_SIZE
#define ORACLE_BLOCK_SIZE 512
#endif
#ifndef ORACLE_BLOCK_COUNT
#define ORACLE_BLOCK_COUNT 16
#endif
#ifndef ORACLE_IO_SIZE
#define ORACLE_IO_SIZE 16
#endif
#ifndef ORACLE_CACHE_SIZE
#define ORACLE_CACHE_SIZE 64
#endif
#ifndef ORACLE_LOOKAHEAD_SIZE
#define ORACLE_LOOKAHEAD_SIZE 8
#endif
#ifndef ORACLE_BLOCK_CYCLES
#define ORACLE_BLOCK_CYCLES 100
#endif
#ifndef ORACLE_FILE_SIZE
#define ORACLE_FILE_SIZE 6
#endif
enum { BLOCK_SIZE = ORACLE_BLOCK_SIZE, BLOCK_COUNT = ORACLE_BLOCK_COUNT };
static unsigned char image[BLOCK_SIZE * BLOCK_COUNT];
static unsigned char contents[ORACLE_FILE_SIZE];
static unsigned char actual[ORACLE_FILE_SIZE];

static int rd(const struct lfs_config *c, lfs_block_t b, lfs_off_t o,
        void *buffer, lfs_size_t size) {
    (void)c;
    if (b >= BLOCK_COUNT || o + size > BLOCK_SIZE) return LFS_ERR_IO;
    memcpy(buffer, image + b * BLOCK_SIZE + o, size);
    return 0;
}
static int prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t o,
        const void *buffer, lfs_size_t size) {
    const unsigned char *src = buffer;
    (void)c;
    if (b >= BLOCK_COUNT || o + size > BLOCK_SIZE) return LFS_ERR_IO;
    for (lfs_size_t i = 0; i < size; i++) image[b * BLOCK_SIZE + o + i] &= src[i];
    return 0;
}
static int erase(const struct lfs_config *c, lfs_block_t b) {
    (void)c;
    if (b >= BLOCK_COUNT) return LFS_ERR_IO;
    memset(image + b * BLOCK_SIZE, 0xff, BLOCK_SIZE);
    return 0;
}
static int sync_device(const struct lfs_config *c) { (void)c; return 0; }

static const struct lfs_config cfg = {
    .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
    .read_size = ORACLE_IO_SIZE, .prog_size = ORACLE_IO_SIZE, .block_size = BLOCK_SIZE,
    .block_count = BLOCK_COUNT, .block_cycles = ORACLE_BLOCK_CYCLES, .cache_size = ORACLE_CACHE_SIZE,
    .lookahead_size = ORACLE_LOOKAHEAD_SIZE,
};

int main(int argc, char **argv) {
    if (argc != 3) return 1;
#if ORACLE_FILE_SIZE == 6
    memcpy(contents, "oracle", sizeof contents);
#else
    for (size_t i = 0; i < sizeof contents; i++) contents[i] = (unsigned char)(i * 37 + 11);
#endif
    int creating = strcmp(argv[1], "format") == 0;
    if (!creating && strcmp(argv[1], "check") != 0) return 1;
    FILE *f;
    if (creating) {
        memset(image, 0xff, sizeof image);
    } else {
        f = fopen(argv[2], "rb");
        if (!f) return 2;
        size_t n = fread(image, 1, sizeof image, f);
        fclose(f);
        if (n != sizeof image) return 2;
    }

    lfs_t lfs;
    if (creating && lfs_format(&lfs, &cfg)) return 3;
    if (lfs_mount(&lfs, &cfg)) return 4;
    if (lfs_mkdir(&lfs, "dir")) return 5;
    lfs_file_t file;
    if (lfs_file_open(&lfs, &file, "dir/data", LFS_O_WRONLY | LFS_O_CREAT)) return 6;
    if (lfs_file_write(&lfs, &file, contents, sizeof contents) != sizeof contents) return 7;
    if (lfs_file_close(&lfs, &file) || lfs_unmount(&lfs)) return 8;
    if (lfs_mount(&lfs, &cfg)) return 9;
    if (lfs_file_open(&lfs, &file, "dir/data", LFS_O_RDONLY)) return 10;
    if (lfs_file_read(&lfs, &file, actual, sizeof actual) != sizeof actual
            || memcmp(actual, contents, sizeof contents)) return 11;
    if (lfs_file_close(&lfs, &file) || lfs_unmount(&lfs)) return 12;

    if (creating) {
        f = fopen(argv[2], "wb");
        if (!f) return 13;
        size_t n = fwrite(image, 1, sizeof image, f);
        fclose(f);
        if (n != sizeof image) return 13;
    }
    return 0;
}
