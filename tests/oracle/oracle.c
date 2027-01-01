/* Standalone littlefs v2.9 oracle; see docs/parity.md for build instructions. */
#include "lfs.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#if LFS_VERSION != 0x00020009 || LFS_DISK_VERSION != 0x00020001
#error "This oracle requires littlefs C v2.9, disk v2.1"
#endif

enum { MAX_BLOCK_SIZE = 1024, MAX_BLOCK_COUNT = 96 };
static unsigned char image[MAX_BLOCK_SIZE * MAX_BLOCK_COUNT];
static unsigned char live[MAX_BLOCK_COUNT];

static int rd(const struct lfs_config *c, lfs_block_t b, lfs_off_t o, void *p, lfs_size_t n) {
    if (b >= c->block_count || o > c->block_size || n > c->block_size-o || o%16 || n%16) return LFS_ERR_IO;
    memcpy(p, image+b*c->block_size+o, n);
    return 0;
}
static int prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t o, const void *p, lfs_size_t n) {
    const unsigned char *src = p;
    lfs_size_t i;
    if (b >= c->block_count || o > c->block_size || n > c->block_size-o || o%16 || n%16) return LFS_ERR_IO;
    for (i = 0; i < n; i++) image[b*c->block_size+o+i] &= src[i];
    return 0;
}
static int erase(const struct lfs_config *c, lfs_block_t b) {
    if (b >= c->block_count) return LFS_ERR_IO;
    memset(image+b*c->block_size, 0xff, c->block_size);
    return 0;
}
static int sync_device(const struct lfs_config *c) { (void)c; return 0; }
static const struct lfs_config cfg = {
    .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
    .read_size = 16, .prog_size = 16, .block_size = 512,
    .block_count = 64, .block_cycles = -1, .cache_size = 128,
    .lookahead_size = 16, .inline_max = 64,
};

static void check(int ok, const char *what) {
    if (!ok) { fprintf(stderr, "oracle: %s\n", what); exit(1); }
}
static unsigned char pattern(size_t i) { return (unsigned char)((i*37+11)%256); }
static int mark(void *ctx, lfs_block_t block) {
    const struct lfs_config *c = ctx;
    if (block >= c->block_count) return LFS_ERR_CORRUPT;
    live[block] = 1;
    return 0;
}
static void write_file(lfs_t *lfs, const char *name, const unsigned char *data, size_t size) {
    lfs_file_t f;
    check(lfs_file_open(lfs, &f, name, LFS_O_WRONLY | LFS_O_CREAT | LFS_O_TRUNC) == 0, "open for write");
    check(lfs_file_write(lfs, &f, data, (lfs_size_t)size) == (lfs_ssize_t)size, "write");
    check(lfs_file_close(lfs, &f) == 0, "close after write");
}
static void read_file(lfs_t *lfs, const char *name, const unsigned char *expected, size_t size) {
    lfs_file_t f;
    unsigned char data[1600];
    check(size <= sizeof(data), "test buffer");
    check(lfs_file_open(lfs, &f, name, LFS_O_RDONLY) == 0, "open for read");
    check(lfs_file_size(lfs, &f) == (lfs_soff_t)size, "file size");
    check(lfs_file_read(lfs, &f, data, (lfs_size_t)size) == (lfs_ssize_t)size, "read");
    check(memcmp(data, expected, size) == 0, "file contents");
    check(lfs_file_read(lfs, &f, data, 1) == 0, "EOF");
    check(lfs_file_close(lfs, &f) == 0, "close after read");
}
static void write_sparse(lfs_t *lfs) {
    lfs_file_t f;
    check(lfs_file_open(lfs, &f, "charlie", LFS_O_WRONLY | LFS_O_CREAT) == 0, "open sparse");
    check(lfs_file_write(lfs, &f, "a", 1) == 1, "write sparse prefix");
    check(lfs_file_seek(lfs, &f, 4, LFS_SEEK_SET) == 4, "seek sparse");
    check(lfs_file_write(lfs, &f, "z", 1) == 1, "write sparse suffix");
    check(lfs_file_truncate(lfs, &f, 8) == 0, "extend sparse");
    check(lfs_file_close(lfs, &f) == 0, "close sparse");
}
int main(int argc, char **argv) {
    lfs_t lfs;
    struct lfs_config config = cfg;
    unsigned char data[1300];
    size_t i;
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    check(argc == 3, "expected seed or verify and block size");
    if (!strcmp(argv[2], "256")) { config.block_size = 256; config.block_count = 96; config.inline_max = 32; }
    else if (!strcmp(argv[2], "512")) { config.block_size = 512; config.block_count = 64; }
    else if (!strcmp(argv[2], "1024")) { config.block_size = 1024; config.block_count = 32; }
    else check(0, "unsupported geometry");
    for (i = 0; i < sizeof(data); i++) data[i] = pattern(i);
    if (strcmp(argv[1], "seed") == 0) {
        memset(image, 0xff, sizeof(image));
        check(lfs_format(&lfs, &config) == 0, "format");
        check(lfs_mount(&lfs, &config) == 0, "mount seed");
        write_file(&lfs, "alpha", (const unsigned char *)"from C", 6);
        write_file(&lfs, "bravo", data, sizeof(data));
        write_sparse(&lfs);
        check(lfs_fs_traverse(&lfs, mark, &config) == 0, "traverse");
        check(lfs_unmount(&lfs) == 0, "unmount seed");
        check(fwrite(live, 1, config.block_count, stdout) == config.block_count, "write bitmap");
        check(fwrite(image, 1, config.block_count * config.block_size, stdout) == config.block_count * config.block_size, "write image");
    } else if (strcmp(argv[1], "verify") == 0) {
        check(fread(image, 1, config.block_count * config.block_size, stdin) == config.block_count * config.block_size, "read image");
        check(lfs_mount(&lfs, &config) == 0, "mount Rust image");
        read_file(&lfs, "alpha", (const unsigned char *)"from Rust", 9);
        read_file(&lfs, "bravo", data, sizeof(data));
        read_file(&lfs, "charlie", (const unsigned char *)"a\0\0\0z\0\0\0", 8);
        read_file(&lfs, "yankee", (const unsigned char *)"a\0\0\0z\0\0\0", 8);
        read_file(&lfs, "zulu", data, sizeof(data));
        check(lfs_unmount(&lfs) == 0, "unmount Rust image");
    } else {
        check(0, "unknown command");
    }
    return 0;
}
