/* Oracle for the static v1 reader in unpatched littlefs v2.9.3 migration. */
#define LFS_MIGRATE
#include "lfs.c"
#include <stdio.h>
#include <stdlib.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#if LFS_VERSION != 0x00020009
#error "This oracle requires littlefs v2.9"
#endif

enum { BLOCK_SIZE = 512, BLOCK_COUNT = 16 };
static unsigned char image[BLOCK_SIZE * BLOCK_COUNT];
static unsigned char read_buffer[64], prog_buffer[64], lookahead_buffer[8];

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
    if (argc != 3 && argc != 4) return 2;
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
#endif
    if (fread(image, 1, sizeof image, stdin) != sizeof image) return 3;
    struct lfs_config cfg = {
        .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
        .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
        .block_count = BLOCK_COUNT, .block_cycles = -1,
        .cache_size = 64, .lookahead_size = 8,
        .read_buffer = read_buffer, .prog_buffer = prog_buffer,
        .lookahead_buffer = lookahead_buffer,
    };
    lfs_t lfs;
    struct lfs1 lfs1;
    if (lfs1_mount(&lfs, &lfs1, &cfg)) return 4;
    if (argc == 4 && !strcmp(argv[1], "move")) {
        lfs_block_t words[2] = {(lfs_block_t)strtoul(argv[2], NULL, 10),
            (lfs_block_t)strtoul(argv[3], NULL, 10)};
        int moved = lfs1_moved(&lfs, words);
        if (moved < 0 || lfs1_unmount(&lfs)) return 8;
        printf("%d\n", moved);
        return 0;
    }
    if (argc != 3) return 2;
    lfs_block_t pair[2] = {(lfs_block_t)strtoul(argv[1], NULL, 10),
        (lfs_block_t)strtoul(argv[2], NULL, 10)};
    lfs1_dir_t dir;
    if (lfs1_dir_fetch(&lfs, &dir, pair)) return 5;
    printf("%u %u %u %u %u %u %u\n", dir.pair[0], dir.pair[1], dir.d.rev,
        dir.d.size & 0x7fffffff, dir.d.size >> 31, dir.d.tail[0], dir.d.tail[1]);
    lfs1_entry_t entry;
    int result;
    while ((result = lfs1_dir_next(&lfs, &dir, &entry)) == 0) {
        char name[256] = {0};
        if (lfs1_bd_read(&lfs, dir.pair[0], entry.off + 4 + entry.d.elen + entry.d.alen,
                name, entry.d.nlen)) return 6;
        printf("%u %u %u %u %u %u %s\n", entry.d.type, entry.d.elen,
            entry.d.alen, entry.d.nlen, entry.d.u.dir[0], entry.d.u.dir[1], name);
    }
    if (result != LFS_ERR_NOENT || lfs1_unmount(&lfs)) return 7;
    return 0;
}
