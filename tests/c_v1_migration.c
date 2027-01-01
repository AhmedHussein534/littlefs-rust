/* Interoperability oracle using unmodified littlefs v2.9.3 migration. */
#define LFS_MIGRATE
#include "lfs.c"
#include <stdio.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

enum { BLOCK_SIZE = 512, MAX_BLOCK_COUNT = 32 };
static unsigned char image[BLOCK_SIZE * MAX_BLOCK_COUNT];
static unsigned char read_buffer[64], prog_buffer[64], lookahead_buffer[8];
static lfs_block_t bad_block = (lfs_block_t)-1;
static bool bad_program;

static int rd(const struct lfs_config *c, lfs_block_t b, lfs_off_t off,
        void *buffer, lfs_size_t size) {
    (void)c;
    if (b >= c->block_count || off > BLOCK_SIZE || size > BLOCK_SIZE - off) return LFS_ERR_IO;
    memcpy(buffer, image + b * BLOCK_SIZE + off, size);
    return 0;
}
static int prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t off,
        const void *buffer, lfs_size_t size) {
    (void)c;
    if (b >= c->block_count || off > BLOCK_SIZE || size > BLOCK_SIZE - off) return LFS_ERR_IO;
    if (b == bad_block && bad_program) return LFS_ERR_CORRUPT;
    for (lfs_size_t i = 0; i < size; i++) image[b * BLOCK_SIZE + off + i] &= ((const unsigned char *)buffer)[i];
    return 0;
}
static int erase(const struct lfs_config *c, lfs_block_t b) {
    (void)c;
    if (b >= c->block_count) return LFS_ERR_IO;
    if (b == bad_block && !bad_program) return LFS_ERR_CORRUPT;
    memset(image + b * BLOCK_SIZE, 0xff, BLOCK_SIZE);
    return 0;
}
static int sync_device(const struct lfs_config *c) { (void)c; return 0; }
static int check(lfs_t *lfs, const char *path, const char *expected, int size) {
    lfs_file_t file;
    unsigned char file_buffer[64];
    struct lfs_file_config file_cfg = {.buffer = file_buffer};
    if (lfs_file_opencfg(lfs, &file, path, LFS_O_RDONLY, &file_cfg)) return 1;
    unsigned char data[2001];
    int n = lfs_file_read(lfs, &file, data, sizeof data);
    if (n != size || lfs_file_close(lfs, &file)) return 2;
    for (int i = 0; i < size; i++) {
        unsigned char want = expected ? (unsigned char)expected[i] : (unsigned char)(i * 37 + 11);
        if (data[i] != want) return 3;
    }
    return 0;
}
struct block_probe { lfs_block_t target; bool seen; };
static int probe_block(void *data, lfs_block_t block) {
    struct block_probe *probe = data;
    if (block == probe->target) probe->seen = true;
    return 0;
}
int main(int argc, char **argv) {
    if (argc != 2) return 2;
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    size_t image_size = fread(image, 1, sizeof image, stdin);
    if (image_size < 2 * BLOCK_SIZE || image_size % BLOCK_SIZE) return 3;
    struct lfs_config cfg = {
        .read = rd, .prog = prog, .erase = erase, .sync = sync_device,
        .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
        .block_count = (lfs_size_t)(image_size / BLOCK_SIZE), .block_cycles = -1,
        .cache_size = 64, .lookahead_size = 8,
        .read_buffer = read_buffer, .prog_buffer = prog_buffer,
        .lookahead_buffer = lookahead_buffer,
    };
    lfs_t lfs;
    unsigned int bad;
    if (sscanf(argv[1], "bad-erase-%u", &bad) == 1) {
        bad_block = bad;
    } else if (sscanf(argv[1], "bad-program-%u", &bad) == 1) {
        bad_block = bad;
        bad_program = true;
    }
    if (!strcmp(argv[1], "migrate") || bad_block != (lfs_block_t)-1) {
        int error = lfs_migrate(&lfs, &cfg);
        if (error) { fprintf(stderr, "lfs_migrate: %d\n", error); return 4; }
        return fwrite(image, 1, image_size, stdout) == image_size ? 0 : 5;
    }
    if (!strcmp(argv[1], "alias-diagnose")) {
        struct lfs_info info;
        if (lfs_mount(&lfs, &cfg)) return 6;
        int before = lfs_fs_size(&lfs);
        int remove = lfs_remove(&lfs, "dir2");
        int after = lfs_fs_size(&lfs);
        int stat = lfs_stat(&lfs, "dir", &info);
        lfs_file_t file;
        unsigned char file_buffer[64], payload[1000];
        memset(payload, 0x5a, sizeof payload);
        struct lfs_file_config file_cfg = {.buffer = file_buffer};
        int open = lfs_file_opencfg(&lfs, &file, "dir/marker", LFS_O_WRONLY | LFS_O_CREAT, &file_cfg);
        if (open) return 10;
        int written = lfs_file_write(&lfs, &file, payload, sizeof payload);
        int sync = lfs_file_sync(&lfs, &file);
        struct block_probe probe = {.target = file.ctz.head, .seen = false};
        int close = lfs_file_close(&lfs, &file);
        int traverse = lfs_fs_traverse(&lfs, probe_block, &probe);
        printf("%d %d %d %d %d %d %d %d %d", before, remove, after, stat,
                open, written, sync, close, traverse ? traverse : (int)probe.seen);
        return lfs_unmount(&lfs) ? 8 : 0;
    }
    if (strcmp(argv[1], "check") && strcmp(argv[1], "check-move") &&
            strcmp(argv[1], "check-shared") && strcmp(argv[1], "check-shared-large") &&
            strcmp(argv[1], "check-orphan") && strcmp(argv[1], "check-many") &&
            strcmp(argv[1], "check-many-written") && strcmp(argv[1], "check-child-many") &&
            strcmp(argv[1], "check-two-dirs") && strcmp(argv[1], "check-two-dirs-write") &&
            strcmp(argv[1], "check-empty-dir") && strcmp(argv[1], "check-many-50")) return 2;
    if (lfs_mount(&lfs, &cfg)) return 6;
    if (!strcmp(argv[1], "check-empty-dir")) {
        struct lfs_info info;
        if (lfs_stat(&lfs, "dir", &info) || info.type != LFS_TYPE_DIR ||
                check(&lfs, "alpha", "v1-data", 7) || check(&lfs, "large", NULL, 2000)) return 7;
        return lfs_unmount(&lfs) ? 8 : 0;
    }
    if (!strcmp(argv[1], "check-orphan")) {
        struct lfs_info info;
        if (lfs_stat(&lfs, "dir", &info) != LFS_ERR_NOENT ||
                check(&lfs, "alpha", "v1-data", 7) || check(&lfs, "large", NULL, 2000)) return 7;
        return lfs_unmount(&lfs) ? 8 : 0;
    }
    if (!strcmp(argv[1], "check-move")) {
        struct lfs_info info;
        if (lfs_stat(&lfs, "alpha", &info) != LFS_ERR_NOENT ||
                check(&lfs, "dir/nested", "v1-data", 7) || check(&lfs, "large", NULL, 2000)) return 7;
        return lfs_unmount(&lfs) ? 8 : 0;
    }
    if (!strcmp(argv[1], "check-shared") || !strcmp(argv[1], "check-shared-large")) {
        bool large = !strcmp(argv[1], "check-shared-large");
        if (check(&lfs, "alpha", "v1-data", 7) ||
                check(&lfs, "dir/nested", large ? NULL : "v1-data", large ? 2000 : 7) ||
                check(&lfs, "large", NULL, 2000)) return 7;
        return lfs_unmount(&lfs) ? 8 : 0;
    }
    if (check(&lfs, "alpha", "v1-data", 7) || check(&lfs, "dir/nested", "nested", 6)
            || check(&lfs, "large", NULL, 2000)) return 7;
    if ((!strcmp(argv[1], "check-two-dirs") || !strcmp(argv[1], "check-two-dirs-write")) &&
            check(&lfs, "dir2/nested", "nested", 6)) return 7;
    if (!strcmp(argv[1], "check-two-dirs-write")) {
        unsigned char file_buffer[64];
        struct lfs_file_config file_cfg = {.buffer = file_buffer};
        for (int i = 0; i < 30; i++) {
            lfs_file_t file;
            if (lfs_file_opencfg(&lfs, &file, "dir2/marker",
                    LFS_O_WRONLY | LFS_O_CREAT | LFS_O_TRUNC, &file_cfg) ||
                    lfs_file_write(&lfs, &file, "x", 1) != 1 ||
                    lfs_file_close(&lfs, &file)) return 9;
        }
        if (check(&lfs, "dir2/marker", "x", 1) ||
                check(&lfs, "dir2/nested", "nested", 6)) return 9;
    }
    if (!strcmp(argv[1], "check-many") || !strcmp(argv[1], "check-many-written") ||
            !strcmp(argv[1], "check-child-many") || !strcmp(argv[1], "check-many-50")) {
        bool written = !strcmp(argv[1], "check-many-written");
        bool child = !strcmp(argv[1], "check-child-many");
        char path[16];
        int count = !strcmp(argv[1], "check-many-50") ? 50 : 25;
        for (int i = 0; i < count; i++) {
            snprintf(path, sizeof path, child ? "dir/f%02d" : "f%02d", i);
            if (check(&lfs, path, written && i == 0 ? "x" : "", written && i == 0 ? 1 : 0)) return 7;
        }
    }
    return lfs_unmount(&lfs) ? 8 : 0;
}
