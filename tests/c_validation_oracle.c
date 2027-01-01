/* Small, geometry-selectable littlefs v2.9 validation adapter. */
#include "lfs.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#if LFS_VERSION != 0x00020009 || LFS_DISK_VERSION != 0x00020001
#error "requires littlefs v2.9, disk v2.1"
#endif

#define BLOCKS 64
#define MAX_SIZE 1024
static unsigned char image[BLOCKS * MAX_SIZE];
static int cut = -1, stopped, torn, testing;
static unsigned operations, kinds;

static int trip(void) {
    if (stopped) return 2;
    if (testing && (cut < 0 ? (operations++, 0) : operations++ == (unsigned)cut)) {
        stopped = 1;
        return 1;
    }
    return 0;
}
static int read_block(const struct lfs_config *c, lfs_block_t b, lfs_off_t o, void *p, lfs_size_t n) {
    if (b >= c->block_count || o > c->block_size || n > c->block_size-o || o%c->read_size || n%c->read_size) return LFS_ERR_IO;
    if (stopped) return LFS_ERR_IO;
    memcpy(p, image+b*c->block_size+o, n);
    return 0;
}
static int program_block(const struct lfs_config *c, lfs_block_t b, lfs_off_t o, const void *p, lfs_size_t n) {
    const unsigned char *src = p;
    if (b >= c->block_count || o > c->block_size || n > c->block_size-o || o%c->prog_size || n%c->prog_size) return LFS_ERR_IO;
    if (testing) kinds |= 1;
    int fail = trip();
    if (!fail || (torn && fail == 1)) {
        lfs_size_t limit = fail ? n/2 : n;
        for (lfs_size_t i = 0; i < limit; i++) image[b*c->block_size+o+i] &= src[i];
    }
    return fail ? LFS_ERR_IO : 0;
}
static int erase_block(const struct lfs_config *c, lfs_block_t b) {
    if (b >= c->block_count) return LFS_ERR_IO;
    if (testing) kinds |= 2;
    int fail = trip();
    if (!fail || (torn && fail == 1)) memset(image+b*c->block_size, 0xff, fail ? c->block_size/2 : c->block_size);
    return fail ? LFS_ERR_IO : 0;
}
static int sync_block(const struct lfs_config *c) { (void)c; if (testing) kinds |= 4; return trip() ? LFS_ERR_IO : 0; }
static int put_u32(unsigned value) {
    unsigned char b[4] = {(unsigned char)value, (unsigned char)(value>>8), (unsigned char)(value>>16), (unsigned char)(value>>24)};
    return fwrite(b, 1, 4, stdout) == 4;
}
int main(int argc, char **argv) {
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    if (argc < 3) return 2;
    unsigned size = (unsigned)strtoul(argv[2], NULL, 10);
    if (size != 256 && size != 512 && size != 1024) return 3;
    unsigned unit = size == 1024 ? 32 : 16;
    struct lfs_config cfg = {
        .read = read_block, .prog = program_block, .erase = erase_block, .sync = sync_block,
        .read_size = unit, .prog_size = unit, .block_size = size, .block_count = BLOCKS,
        .block_cycles = -1, .cache_size = size == 256 ? 64 : 128, .lookahead_size = 8,
    };
    size_t bytes = size*BLOCKS;
    lfs_t lfs;
    int err = 0;
    unsigned value = 0;
    if (!strcmp(argv[1], "format")) {
        memset(image, 0xff, bytes);
        err = lfs_format(&lfs, &cfg);
    } else {
        if (fread(image, 1, bytes, stdin) != bytes) return 4;
        err = lfs_mount(&lfs, &cfg);
        if (!err) {
            if (!strcmp(argv[1], "mount")) { }
            else if (!strcmp(argv[1], "recover")) err = lfs_fs_mkconsistent(&lfs);
            else if (argc < 4) return 5;
            else if (!strcmp(argv[1], "mkdir")) err = lfs_mkdir(&lfs, argv[3]);
            else if (!strcmp(argv[1], "remove")) err = lfs_remove(&lfs, argv[3]);
            else if (!strcmp(argv[1], "rename") && argc == 5) err = lfs_rename(&lfs, argv[3], argv[4]);
            else if (!strcmp(argv[1], "touch")) {
                lfs_file_t f;
                err = lfs_file_open(&lfs, &f, argv[3], LFS_O_WRONLY | LFS_O_CREAT);
                if (!err) err = lfs_file_close(&lfs, &f);
            } else if (!strcmp(argv[1], "stat")) {
                struct lfs_info info;
                err = lfs_stat(&lfs, argv[3], &info);
                if (!err) value = info.type;
            } else if (!strcmp(argv[1], "fault-mkdir") && argc == 6) {
                cut = atoi(argv[4]); torn = atoi(argv[5]); testing = 1;
                err = lfs_mkdir(&lfs, argv[3]);
                value = operations | (kinds << 16);
            } else return 6;
            lfs_unmount(&lfs);
        }
    }
    if (!put_u32((unsigned)err) || !put_u32(value) || fwrite(image, 1, bytes, stdout) != bytes) return 7;
    return 0;
}
