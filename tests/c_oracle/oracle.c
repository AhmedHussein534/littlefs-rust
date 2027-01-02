/* Test-only command-line adapter for upstream littlefs v2.9.3. */
/* Include the reference implementation so its static lfs_bd_* helpers can
 * also be exercised directly. Do not separately compile lfs.c. */
#include "littlefs/lfs.c"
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

#define BLOCK_SIZE 512
#define BLOCK_COUNT 64
#define IMAGE_SIZE (BLOCK_SIZE * BLOCK_COUNT)
static unsigned char image[IMAGE_SIZE];
static int cut = -1;
static int operations;
static int stopped;

static int power_cut(void) {
    if (stopped || (cut >= 0 && operations++ == cut)) {
        stopped = 1;
        return 1;
    }
    return 0;
}

static char fault_kind;
static long fault_at = -1;
static unsigned long fault_count;
static int fault_tripped;
static int fault_torn;
static lfs_block_t bad_block = (lfs_block_t)-1;

static int fail(char kind) {
    if (fault_tripped) return 1;
    if (fault_kind == kind || (fault_kind == 'w' && (kind == 'p' || kind == 'e' || kind == 's'))) {
        if (fault_at >= 0 && fault_count == (unsigned long)fault_at) {
            fault_tripped = 1;
            fault_count++;
            return 1;
        }
        fault_count++;
    }
    return 0;
}

static int bd_read(const struct lfs_config *c, lfs_block_t b, lfs_off_t o,
        void *buffer, lfs_size_t size) {
    (void)c;
    if (b >= BLOCK_COUNT || o > BLOCK_SIZE || size > BLOCK_SIZE-o || o%16 || size%16) return LFS_ERR_IO;
    if (fail('r')) { fault_tripped = 2; return LFS_ERR_IO; }
    memcpy(buffer, image + b * BLOCK_SIZE + o, size);
    return 0;
}
static int bd_prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t o,
        const void *buffer, lfs_size_t size) {
    const unsigned char *src = buffer;
    (void)c;
    if (b >= BLOCK_COUNT || o > BLOCK_SIZE || size > BLOCK_SIZE-o || o%16 || size%16) return LFS_ERR_IO;
    if (power_cut()) return LFS_ERR_IO;
    if (fail('p')) {
        if (fault_torn && fault_tripped == 1) {
            for (lfs_size_t i = 0; i < size/2; i++) image[b * BLOCK_SIZE + o + i] &= src[i];
        }
        fault_tripped = 2;
        return LFS_ERR_IO;
    }
    for (lfs_size_t i = 0; i < size; i++) image[b * BLOCK_SIZE + o + i] &= src[i];
    if (fault_kind == 'c' && size) {
        image[b * BLOCK_SIZE + o] &= 0xfe;
        fault_count++;
    }
    return 0;
}
static int bd_erase(const struct lfs_config *c, lfs_block_t b) {
    (void)c;
    if (b >= BLOCK_COUNT) return LFS_ERR_IO;
    if (fault_kind == 'f' && b == bad_block) return LFS_ERR_CORRUPT;
    if (fault_kind == 'b' && b >= 2) {
        if (bad_block == (lfs_block_t)-1) bad_block = b;
        if (b == bad_block) return LFS_ERR_CORRUPT;
    }
    if (power_cut()) return LFS_ERR_IO;
    if (fault_kind == 'm' && b < 2 && fail('m')) return LFS_ERR_IO;
    if (fail('e')) {
        if (fault_torn && fault_tripped == 1) {
            memset(image + b * BLOCK_SIZE, 0xff, BLOCK_SIZE/2);
        }
        fault_tripped = 2;
        return LFS_ERR_IO;
    }
    memset(image + b * BLOCK_SIZE, 0xff, BLOCK_SIZE);
    return 0;
}
static int bd_sync(const struct lfs_config *c) {
    (void)c;
    if (power_cut()) return LFS_ERR_IO;
    if (fail('s')) { fault_tripped = 2; return LFS_ERR_IO; }
    return 0;
}

static const struct lfs_config cfg = {
    .read = bd_read, .prog = bd_prog, .erase = bd_erase, .sync = bd_sync,
    .read_size = 16, .prog_size = 16, .block_size = BLOCK_SIZE,
    .block_count = BLOCK_COUNT, .block_cycles = -1,
    .cache_size = 128, .lookahead_size = 16,
};

static int block_test(char kind) {
    lfs_t lfs = {0};
    unsigned char rbuf[128], pbuf[128], overlay[32] = {0}, data[21];
    lfs_cache_t rcache = {0}, pcache = {0};
    uint32_t crc = 0xffffffff;
    int cmp = -1;
    int err;
    memset(image, 0xff, sizeof(image));
    lfs.cfg = &cfg;
    lfs.block_count = BLOCK_COUNT;
    rcache.buffer = rbuf;
    pcache.buffer = pbuf;
    lfs_cache_zero(&lfs, &rcache);
    lfs_cache_zero(&lfs, &pcache);
    for (size_t i = 0; i < sizeof(data); i++) data[i] = (unsigned char)(i*11+3);
    fault_kind = kind == 'n' ? 0 : kind;
    fault_at = 0;
    err = lfs_bd_erase(&lfs, 3);
    if (!err) err = lfs_bd_prog(&lfs, &pcache, &rcache, true, 3, 3, data, sizeof(data));
    if (!err) err = lfs_bd_read(&lfs, &pcache, &rcache, 32, 3, 0, overlay, sizeof(overlay));
    if (!err) err = lfs_bd_sync(&lfs, &pcache, &rcache, true);
    if (!err) {
        cmp = lfs_bd_cmp(&lfs, NULL, &rcache, 21, 3, 3, data, sizeof(data));
        if (cmp < 0) err = cmp;
    }
    if (!err) err = lfs_bd_crc(&lfs, NULL, &rcache, 32, 3, 0, 32, &crc);
    if (printf("%d %lu %u %d\n", err, fault_count, crc, cmp) < 0) return 18;
    if (fwrite(overlay, 1, sizeof(overlay), stdout) != sizeof(overlay)) return 15;
    if (fwrite(image + 3*BLOCK_SIZE, 1, BLOCK_SIZE, stdout) != BLOCK_SIZE) return 15;
    return 0;
}

int main(int argc, char **argv) {
    lfs_t lfs;
    lfs_file_t file;
    struct lfs_config config = cfg;
    unsigned char data[65536];
    int result = 0;
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    if (argc < 2) return 2;
#ifdef LFS_MULTIVERSION
    const char *disk_version = getenv("LFS_TEST_DISK_VERSION");
    if (disk_version) config.disk_version = (uint32_t)strtoul(disk_version, NULL, 0);
#endif

    if (!strcmp(argv[1], "block")) {
        if (argc != 3 || strlen(argv[2]) != 1 || !strchr("nrpesc", argv[2][0])) return 16;
        return block_test(argv[2][0]);
    }
    if (!strcmp(argv[1], "format") || !strcmp(argv[1], "format-small")) {
        memset(image, 0xff, sizeof(image));
        if (!strcmp(argv[1], "format-small")) config.block_count = 32;
        if (lfs_format(&lfs, &config) < 0) return 3;
    } else {
        if ((argc != 3 && !(argc == 4 && !strcmp(argv[1], "rename"))
                    && !(argc == 4 && !strcmp(argv[1], "open-flags"))
                    && !(argc == 4 && !strcmp(argv[1], "fill-write"))
                    && !(argc == 6 && !strcmp(argv[1], "fault-write")))
                || fread(image, 1, sizeof(image), stdin) != sizeof(image)) return 4;
        if (!strcmp(argv[1], "grow") || !strcmp(argv[1], "count") ||
                !strcmp(argv[1], "read-auto") || !strcmp(argv[1], "getattr-auto")) config.block_count = 0;
        if (!strcmp(argv[1], "write-small") ||
                !strcmp(argv[1], "write-nested-small")) config.block_count = 32;
        if (!strcmp(argv[1], "gc")) config.compact_thresh = (lfs_size_t)-1;
        if (!strcmp(argv[1], "gap-inline-disabled-retry")) config.inline_max = (lfs_size_t)-1;
        if (!strcmp(argv[1], "relocate-cut")) config.block_cycles = 1;
        if (lfs_mount(&lfs, &config) < 0) return 5;
        if (!strcmp(argv[1], "move-setup") || !strcmp(argv[1], "shared-setup")) {
            if (lfs_mkdir(&lfs, "/src") < 0 || lfs_mkdir(&lfs, "/dst") < 0) return 16;
            if (lfs_file_open(&lfs, &file, "/src/file", LFS_O_WRONLY | LFS_O_CREAT) < 0) return 17;
            if (lfs_file_write(&lfs, &file, "move data", 9) != 9) return 18;
            if (lfs_file_close(&lfs, &file) < 0) return 19;
            if (!strcmp(argv[1], "shared-setup")) {
                if (lfs_file_open(&lfs, &file, "/src/tmp", LFS_O_WRONLY | LFS_O_CREAT) < 0) return 21;
                if (lfs_file_close(&lfs, &file) < 0) return 22;
                if (lfs_rename(&lfs, "/src/tmp", "/dst/tmp") < 0) return 23;
            }
        } else if (!strcmp(argv[1], "move-cut")) {
            cut = atoi(argv[2]);
            (void)lfs_rename(&lfs, "/src/file", "/dst/file");
        } else if (!strcmp(argv[1], "orphan-cut")) {
            cut = atoi(argv[2]);
            (void)lfs_remove(&lfs, "/dst");
        } else if (!strcmp(argv[1], "relocate-cut")) {
            const char *path = "/src";
            lfs_mdir_t parent, dir;
            lfs_block_t pair[2];
            lfs_stag_t tag = lfs_dir_find(&lfs, &parent, &path, NULL);
            if (tag < 0 || lfs_tag_type3(tag) != LFS_TYPE_DIR) return 22;
            if (lfs_dir_get(&lfs, &parent, LFS_MKTAG(0x700, 0x3ff, 0),
                    LFS_MKTAG(LFS_TYPE_STRUCT, lfs_tag_id(tag), 8), pair) < 0) return 23;
            lfs_pair_fromle32(pair);
            if (lfs_dir_fetch(&lfs, &dir, pair) < 0) return 24;
            /* Force a wear-level relocation without modifying directory content. */
            dir.rev += (2 + 3 - dir.rev % 3) % 3;
            dir.erased = false;
            cut = atoi(argv[2]);
            (void)lfs_dir_orphaningcommit(&lfs, &dir, NULL, 0);
        } else if (!strcmp(argv[1], "root-bad-compact")) {
            lfs_mdir_t root;
            if (lfs_dir_fetch(&lfs, &root, (const lfs_block_t[2]){0, 1}) < 0) return 24;
            bad_block = root.pair[1];
            fault_kind = 'f';
            int err = lfs_dir_compact(&lfs, &root, NULL, 0, &root, 0, root.count);
            fault_kind = 0;
            if (lfs_unmount(&lfs) < 0) return 14;
            if (printf("%d\n", err) < 0) return 18;
            return 0;
        } else if (!strcmp(argv[1], "consistent")) {
            if (lfs_fs_mkconsistent(&lfs) < 0) return 20;
        } else if (!strcmp(argv[1], "partial-erase-retry") ||
                !strcmp(argv[1], "partial-inline-erase-retry") ||
                !strcmp(argv[1], "first-erase-retry")) {
            int partial = strcmp(argv[1], "first-erase-retry") != 0;
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR | LFS_O_APPEND) < 0) return 17;
            memset(data, 'P', 1200);
            fault_kind = 'e';
            fault_at = partial ? 1 : 0;
            fault_count = 0;
            fault_tripped = 0;
            if (lfs_file_write(&lfs, &file, data, 1200) != LFS_ERR_IO ||
                    !(file.flags & LFS_F_ERRED) ||
                    lfs_file_tell(&lfs, &file) != (partial ? 512 : 400)) return 18;
            if (lfs_file_sync(&lfs, &file) < 0 || !(file.flags & LFS_F_ERRED)) return 19;
            fault_kind = 0;
            fault_tripped = 0;
            if (lfs_file_write(&lfs, &file, "tail", 4) != 4 || (file.flags & LFS_F_ERRED)) return 20;
            if (lfs_file_close(&lfs, &file) < 0) return 21;
        } else if (!strcmp(argv[1], "fill-write")) {
            /* Overfill the disk at a position, then report how C behaves. */
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR) < 0) return 17;
            if (lfs_file_seek(&lfs, &file, atol(argv[3]), LFS_SEEK_SET) < 0) return 18;
            memset(data, 'F', 40000);
            int written = (int)lfs_file_write(&lfs, &file, data, 40000);
            int tell = (int)lfs_file_tell(&lfs, &file);
            int size = (int)lfs_file_size(&lfs, &file);
            int synced = lfs_file_sync(&lfs, &file);
            int tail = (int)lfs_file_write(&lfs, &file, "tail", 4);
            int tail_tell = (int)lfs_file_tell(&lfs, &file);
            int tail_size = (int)lfs_file_size(&lfs, &file);
            int closed = lfs_file_close(&lfs, &file);
            int removed = lfs_remove(&lfs, "other");
            if (lfs_unmount(&lfs) < 0) return 14;
            if (printf("%d %d %d %d %d %d %d %d %d\n", written, tell, size, synced,
                    tail, tail_tell, tail_size, closed, removed) < 0) return 18;
            if (fwrite(image, 1, sizeof(image), stdout) != sizeof(image)) return 15;
            return 0;
        } else if (!strcmp(argv[1], "overwrite-erase-retry")) {
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR) < 0) return 17;
            fault_kind = 'e';
            fault_at = 1;
            fault_count = 0;
            fault_tripped = 0;
            uint8_t bytes[900];
            memset(bytes, 'W', sizeof(bytes));
            if (lfs_file_write(&lfs, &file, bytes, sizeof(bytes)) != LFS_ERR_IO ||
                    !(file.flags & LFS_F_ERRED) || lfs_file_tell(&lfs, &file) != 512) return 19;
            if (lfs_file_sync(&lfs, &file) < 0 || !(file.flags & LFS_F_ERRED)) return 20;
            fault_kind = 0;
            fault_tripped = 0;
            if (lfs_file_write(&lfs, &file, "tail", 4) != 4 || (file.flags & LFS_F_ERRED)) return 21;
            if (lfs_file_close(&lfs, &file) < 0) return 22;
        } else if (!strcmp(argv[1], "gap-erase-retry") ||
                !strcmp(argv[1], "gap-first-erase-retry") ||
                !strcmp(argv[1], "gap-inline-first-erase-retry") ||
                !strcmp(argv[1], "gap-inline-empty-retry") ||
                !strcmp(argv[1], "gap-inline-disabled-retry") ||
                !strcmp(argv[1], "gap-program-retry")) {
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR) < 0) return 17;
            if (lfs_file_seek(&lfs, &file, 1400, LFS_SEEK_SET) != 1400) return 18;
            int program = !strcmp(argv[1], "gap-program-retry");
            fault_kind = program ? 'p' : 'e';
            int inline_disabled = !strcmp(argv[1], "gap-inline-disabled-retry");
            int inline_first = inline_disabled || !strcmp(argv[1], "gap-inline-first-erase-retry") ||
                    !strcmp(argv[1], "gap-inline-empty-retry");
            fault_at = program ? 3 : (inline_first || !strcmp(argv[1], "gap-first-erase-retry") ? 0 : 1);
            fault_count = 0;
            fault_tripped = 0;
            if (lfs_file_write(&lfs, &file, "target", 6) != LFS_ERR_IO ||
                    !(file.flags & LFS_F_ERRED) || lfs_file_tell(&lfs, &file) !=
                    (program ? 511 : (inline_disabled ? 20 : (inline_first ? 64 : (!strcmp(argv[1], "gap-first-erase-retry") ? 400 : 512))))) return 19;
            if (lfs_file_sync(&lfs, &file) < 0 || !(file.flags & LFS_F_ERRED)) return 20;
            fault_kind = 0;
            fault_tripped = 0;
            if (lfs_file_write(&lfs, &file, "tail", 4) != 4 || (file.flags & LFS_F_ERRED)) return 21;
            if (lfs_file_close(&lfs, &file) < 0) return 22;
        } else if (!strcmp(argv[1], "sync-retry") ||
                !strcmp(argv[1], "sync-commit-fail")) {
            int commit_fail = !strcmp(argv[1], "sync-commit-fail");
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR | LFS_O_APPEND) < 0) return 17;
            if (lfs_file_write(&lfs, &file, "before", 6) != 6) return 18;
            fault_kind = 's';
            fault_at = commit_fail ? 1 : 0;
            fault_count = 0;
            fault_tripped = 0;
            if (lfs_file_sync(&lfs, &file) != LFS_ERR_IO ||
                    !!(file.flags & LFS_F_ERRED) != commit_fail) return 19;
            fault_kind = 0;
            fault_tripped = 0;
            if (lfs_file_sync(&lfs, &file) < 0 ||
                    !!(file.flags & LFS_F_ERRED) != commit_fail) return 20;
            if (lfs_file_close(&lfs, &file) < 0) return 21;
        } else if (!strcmp(argv[1], "bad-write")) {
            size_t n = fread(data, 1, sizeof(data), stdin);
            if (!feof(stdin)) return 6;
            fault_kind = 'b';
            int err = lfs_file_open(&lfs, &file, argv[2], LFS_O_WRONLY | LFS_O_TRUNC);
            if (!err) {
                lfs_ssize_t written = lfs_file_write(&lfs, &file, data, (lfs_size_t)n);
                if (written != (lfs_ssize_t)n) return 17;
                err = lfs_file_close(&lfs, &file);
            }
            if (err || bad_block == (lfs_block_t)-1) return 18;
            fault_kind = 0;
            if (lfs_unmount(&lfs) < 0) return 14;
            if (printf("%lu\n", (unsigned long)bad_block) < 0) return 18;
            if (fwrite(image, 1, sizeof(image), stdout) != sizeof(image)) return 15;
            return 0;
        } else if (!strcmp(argv[1], "fault-write")) {
            if (argc != 6 || strlen(argv[3]) != 1 || !strchr("rpeswm", argv[3][0])) return 16;
            size_t n = fread(data, 1, sizeof(data), stdin);
            if (!feof(stdin)) return 6;
            fault_kind = argv[3][0];
            fault_at = strtol(argv[4], NULL, 10);
            fault_torn = atoi(argv[5]);
            int err = lfs_file_open(&lfs, &file, argv[2], LFS_O_WRONLY | LFS_O_CREAT | LFS_O_TRUNC);
            if (err == 0) {
                lfs_ssize_t written = lfs_file_write(&lfs, &file, data, (lfs_size_t)n);
                if (written < 0) err = (int)written;
                else if ((size_t)written != n) return 17;
                int close_err = lfs_file_close(&lfs, &file);
                if (err == 0) err = close_err;
            }
            fault_kind = 0;
            fault_tripped = 0;
            if (lfs_unmount(&lfs) < 0) return 14;
            if (printf("%d %lu\n", err, fault_count) < 0) return 18;
            if (fwrite(image, 1, sizeof(image), stdout) != sizeof(image)) return 15;
            return 0;
        } else if (!strcmp(argv[1], "write") || !strcmp(argv[1], "write-small") ||
                !strcmp(argv[1], "write-nested") || !strcmp(argv[1], "write-nested-small")) {
            size_t n = fread(data, 1, sizeof(data), stdin);
            if (!feof(stdin)) return 6;
            if ((!strcmp(argv[1], "write-nested") || !strcmp(argv[1], "write-nested-small"))
                    && lfs_mkdir(&lfs, "dir") < 0) return 19;
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_WRONLY | LFS_O_CREAT | LFS_O_TRUNC) < 0) return 7;
            if (lfs_file_write(&lfs, &file, data, (lfs_size_t)n) != (lfs_ssize_t)n) return 8;
            if (lfs_file_close(&lfs, &file) < 0) return 9;
        } else if (!strcmp(argv[1], "attr-handles")) {
            unsigned char value[3] = {'o', 'n', 'e'};
            struct lfs_attr attrs[] = {{.type = 7, .buffer = value, .size = sizeof(value)}};
            struct lfs_file_config file_config = {.attrs = attrs, .attr_count = 1};
            if (lfs_file_opencfg(&lfs, &file, argv[2], LFS_O_RDWR | LFS_O_CREAT, &file_config) < 0) return 16;
            if (lfs_file_write(&lfs, &file, "abc", 3) != 3 || lfs_file_sync(&lfs, &file) < 0) return 17;
            memcpy(value, "two", 3);
            if (lfs_file_sync(&lfs, &file) < 0) return 18;
            unsigned char check[3];
            if (lfs_getattr(&lfs, argv[2], 7, check, sizeof(check)) != 3 || memcmp(check, "one", 3)) return 19;
            if (lfs_file_write(&lfs, &file, "d", 1) != 1 || lfs_file_close(&lfs, &file) < 0) return 20;
            memset(value, 0, sizeof(value));
            if (lfs_file_opencfg(&lfs, &file, argv[2], LFS_O_RDWR, &file_config) < 0) return 21;
            if (memcmp(value, "two", 3) || lfs_file_close(&lfs, &file) < 0) return 22;
            unsigned char padded[5] = {9, 9, 9, 9, 9}, short_value[2] = {9, 9}, missing[2] = {9, 9};
            struct lfs_attr read_attrs[] = {
                {.type = 7, .buffer = padded, .size = sizeof(padded)},
                {.type = 7, .buffer = short_value, .size = sizeof(short_value)},
                {.type = 8, .buffer = missing, .size = sizeof(missing)},
            };
            struct lfs_file_config read_config = {.attrs = read_attrs, .attr_count = 3};
            if (lfs_file_opencfg(&lfs, &file, argv[2], LFS_O_RDONLY, &read_config) < 0) return 23;
            if (memcmp(padded, "two\0\0", 5) || memcmp(short_value, "tw", 2) ||
                    missing[0] != 9 || missing[1] != 9 || lfs_file_close(&lfs, &file) < 0) return 24;
        } else if (!strcmp(argv[1], "handles") || !strcmp(argv[1], "handles-sync") ||
                !strcmp(argv[1], "handles-truncate")) {
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR | LFS_O_CREAT) < 0) return 16;
            if (lfs_file_write(&lfs, &file, "abc", 3) != 3) return 17;
            if (lfs_file_seek(&lfs, &file, 5, LFS_SEEK_SET) != 5) return 18;
            if (lfs_file_write(&lfs, &file, "z", 1) != 1) return 19;
            if (lfs_file_size(&lfs, &file) != 6 || lfs_file_sync(&lfs, &file) < 0) return 20;
            if (strcmp(argv[1], "handles-sync") &&
                    (lfs_file_truncate(&lfs, &file, 3) < 0 || lfs_file_tell(&lfs, &file) != 6)) return 21;
            if (lfs_file_close(&lfs, &file) < 0) return 22;
            if (!strcmp(argv[1], "handles")) {
                if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDWR | LFS_O_APPEND) < 0) return 23;
                if (lfs_file_write(&lfs, &file, "d", 1) != 1) return 24;
                if (lfs_file_close(&lfs, &file) < 0) return 25;
            }
        } else if (!strcmp(argv[1], "read") || !strcmp(argv[1], "read-auto")) {
            if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDONLY) < 0) return 10;
            lfs_ssize_t n = lfs_file_read(&lfs, &file, data, sizeof(data));
            if (n < 0 || fwrite(data, 1, (size_t)n, stdout) != (size_t)n) return 11;
            if (lfs_file_close(&lfs, &file) < 0) return 12;
        } else if (!strcmp(argv[1], "open-flags")) {
            int flags = (int)strtol(argv[3], NULL, 0);
            int err = lfs_file_open(&lfs, &file, argv[2], flags);
            if (!err) err = lfs_file_close(&lfs, &file);
            uint32_t value = (uint32_t)err;
            unsigned char encoded[4] = {(unsigned char)value, (unsigned char)(value >> 8),
                (unsigned char)(value >> 16), (unsigned char)(value >> 24)};
            if (fwrite(encoded, 1, sizeof(encoded), stdout) != sizeof(encoded)) return 17;
        } else if (!strcmp(argv[1], "directory-fixups")) {
            lfs_dir_t d1, d2;
            struct lfs_info info;
            if (lfs_mkdir(&lfs, "/a") < 0 || lfs_mkdir(&lfs, "/c") < 0 ||
                    lfs_dir_open(&lfs, &d1, "/") < 0 || lfs_dir_open(&lfs, &d2, "/") < 0) return 40;
            for (int i = 0; i < 3; i++) if (lfs_dir_read(&lfs, &d1, &info) != 1) return 41;
            for (int i = 0; i < 2; i++) if (lfs_dir_read(&lfs, &d2, &info) != 1) return 42;
            if (lfs_mkdir(&lfs, "/b") < 0) return 43;
            fputc(lfs_dir_tell(&lfs, &d1), stdout); fputc(lfs_dir_tell(&lfs, &d2), stdout);
            if (lfs_dir_read(&lfs, &d1, &info) != 1) return 44; fputc(info.name[0], stdout);
            if (lfs_dir_read(&lfs, &d2, &info) != 1) return 45; fputc(info.name[0], stdout);
            if (lfs_rename(&lfs, "/c", "/z") < 0) return 46;
            fputc(lfs_dir_tell(&lfs, &d1), stdout); fputc(lfs_dir_tell(&lfs, &d2), stdout);
            if (lfs_dir_read(&lfs, &d2, &info) != 1) return 47; fputc(info.name[0], stdout);
            if (lfs_remove(&lfs, "/a") < 0) return 48;
            fputc(lfs_dir_tell(&lfs, &d2), stdout);
            if (lfs_dir_read(&lfs, &d2, &info) != 1) return 49; fputc(info.name[0], stdout);
            if (lfs_dir_seek(&lfs, &d2, 2) < 0 || lfs_dir_read(&lfs, &d2, &info) != 1) return 50;
            fputc(info.name[0], stdout); fputc(lfs_dir_tell(&lfs, &d2), stdout);
            if (lfs_dir_close(&lfs, &d1) < 0 || lfs_dir_close(&lfs, &d2) < 0 || lfs_unmount(&lfs) < 0) return 51;
            return 0;
        } else if (!strcmp(argv[1], "mkdir")) {
            if (lfs_mkdir(&lfs, argv[2]) < 0) return 16;
        } else if (!strcmp(argv[1], "remove")) {
            if (lfs_remove(&lfs, argv[2]) < 0) return 17;
        } else if (!strcmp(argv[1], "rename")) {
            if (lfs_rename(&lfs, argv[2], argv[3]) < 0) return 18;
        } else if (!strcmp(argv[1], "setattr")) {
            size_t n = fread(data, 1, sizeof(data), stdin);
            if (!feof(stdin) || lfs_setattr(&lfs, argv[2], 7, data, (lfs_size_t)n) < 0) return 21;
        } else if (!strcmp(argv[1], "getattr") || !strcmp(argv[1], "getattr-auto") || !strcmp(argv[1], "getattr-mtime")) {
            uint8_t kind = !strcmp(argv[1], "getattr-mtime") ? 't' : 7;
            lfs_ssize_t n = lfs_getattr(&lfs, argv[2], kind, data, sizeof(data));
            if (n < 0 || fwrite(data, 1, (size_t)n, stdout) != (size_t)n) return 21;
        } else if (!strcmp(argv[1], "stat") || !strcmp(argv[1], "exists")) {
            struct lfs_info info;
            int err = lfs_stat(&lfs, argv[2], &info);
            if (err < 0 && (strcmp(argv[1], "exists") || err != LFS_ERR_NOENT)) return 19;
            if (fputc(err < 0 ? 0 : info.type, stdout) == EOF) return 20;
        } else if (!strcmp(argv[1], "size") || !strcmp(argv[1], "count")
                || !strcmp(argv[1], "size-open-duplicate")) {
            if (!strcmp(argv[1], "size-open-duplicate")) {
                if (lfs_file_open(&lfs, &file, argv[2], LFS_O_RDONLY) < 0
                        || (file.flags & LFS_F_INLINE)) return 16;
                file.flags |= LFS_F_DIRTY | LFS_F_WRITING;
                file.block = file.ctz.head;
                file.pos = file.ctz.size;
            }
            lfs_ssize_t n = !strcmp(argv[1], "count")
                ? (lfs_ssize_t)lfs.block_count : lfs_fs_size(&lfs);
            if (!strcmp(argv[1], "size-open-duplicate")) {
                file.flags &= ~(LFS_F_DIRTY | LFS_F_WRITING);
                if (lfs_file_close(&lfs, &file) < 0) return 16;
            }
            if (n < 0) return 16;
            unsigned char encoded[4] = {(unsigned char)n, (unsigned char)(n >> 8),
                (unsigned char)(n >> 16), (unsigned char)(n >> 24)};
            if (fwrite(encoded, 1, sizeof(encoded), stdout) != sizeof(encoded)) return 17;
        } else if (!strcmp(argv[1], "grow")) {
            if (lfs_fs_grow(&lfs, BLOCK_COUNT) < 0) return 18;
        } else if (!strcmp(argv[1], "gc") || !strcmp(argv[1], "gc-auto")) {
            if (lfs_fs_gc(&lfs) < 0) return 20;
        } else if (!strcmp(argv[1], "mkconsistent")) {
            if (lfs_fs_mkconsistent(&lfs) < 0) return 21;
        } else {
            return 13;
        }
        result = lfs_unmount(&lfs);
        if (result < 0) return 14;
    }
    if (strcmp(argv[1], "read") && strcmp(argv[1], "read-auto") && strcmp(argv[1], "getattr") && strcmp(argv[1], "getattr-auto")
            && strcmp(argv[1], "getattr-mtime")
            && strcmp(argv[1], "stat") && strcmp(argv[1], "exists")
            && strcmp(argv[1], "size") && strcmp(argv[1], "count")
            && strcmp(argv[1], "size-open-duplicate")
            && fwrite(image, 1, sizeof(image), stdout) != sizeof(image)) return 15;
    return 0;
}
