#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>
#if defined(__linux__)
#include <sys/syscall.h>
#endif

#define MAX_CONFIGURATION_BYTES (2U * 1024U * 1024U)

#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST_DENY_LINKAT
int emuchef_test_linkat(int old_directory_fd, const char *old_path,
                        int new_directory_fd, const char *new_path, int flags) {
    (void)old_directory_fd;
    (void)old_path;
    (void)new_directory_fd;
    (void)new_path;
    (void)flags;
    errno = EACCES;
    return -1;
}
#endif

#ifdef O_PATH
#define DIRECTORY_OPEN_FLAGS O_PATH
#else
#define DIRECTORY_OPEN_FLAGS O_RDONLY
#endif

struct path_parts {
    char *storage;
    char **items;
    size_t count;
};

struct operation_status {
    int active;
    int stage_fd;
    int mutation_started;
    int complete;
    unsigned int version;
    unsigned int update_sequence;
    char operation_id[129];
    char action[16];
    char relative_path[256];
    char source_sha256[65];
    uint64_t source_length;
    char original_sha256[65];
    uint64_t original_length;
    char phase[16];
    char result_sha256[65];
    uint64_t result_length;
    char write_state[16];
    char flush_state[16];
    char status_name[160];
    char recovery_path[256];
    char stage_name[160];
    char original_name[160];
    uint64_t staged_device;
    uint64_t staged_inode;
    uint64_t original_device;
    uint64_t original_inode;
    int exchange_supported;
    int preserve_probe_pending;
};

static struct operation_status current_operation_status = { .stage_fd = -1 };

static void mark_operation_probe_pending(void);
static void mark_operation_probe_complete(void);

static void fail(const char *action) {
    fprintf(stderr, "selected-root helper %s: %s\n", action, strerror(errno));
    exit(1);
}
static void fail_with_status(int status, const char *action) {
    fprintf(stderr, "selected-root helper %s: %s\n", action, strerror(errno));
    exit(status);
}

static void sync_directory(int directory_fd, const char *action) {
    int readable = openat(directory_fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (readable < 0) {
        fail("open selected-root directory for flush");
    }
    if (fsync(readable) < 0) {
        fail(action);
    }
    close(readable);
}
static void test_final_open_race(int parent_fd, const char *name) {
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    const char *race = getenv("EMU_CHEF_TEST_FINAL_OPEN_RACE");
    if (race != NULL && strcmp(race, "file") == 0) {
        int fd = openat(parent_fd, name,
                        O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                        0644);
        if (fd >= 0) {
            const char marker[] = "concurrent target";
            (void)write(fd, marker, sizeof(marker) - 1);
            (void)fsync(fd);
            close(fd);
        }
    } else if (race != NULL && strcmp(race, "symlink") == 0) {
        (void)symlinkat("/emuchef-test-victim", parent_fd, name);
    }
#else
    (void)parent_fd;
    (void)name;
#endif
}

static void test_partial_final_write(int destination_fd) {
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    const char *partial = getenv("EMU_CHEF_TEST_PARTIAL_FINAL_WRITE");
    if (partial != NULL && strcmp(partial, "1") == 0) {
        const char marker[] = "partial";
        if (write(destination_fd, marker, sizeof(marker) - 1) < 0 ||
            fsync(destination_fd) < 0) {
            fail_with_status(12, "test injected partial configuration write");
        }
        errno = EIO;
        fail_with_status(12, "test injected partial configuration write");
    }
#else
    (void)destination_fd;
#endif
}

/* A raced FIFO must not block final verification. */
static int open_final_configuration_readback(int parent_fd, const char *name,
                                             int flags) {
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    const char *race = getenv("EMU_CHEF_TEST_FINAL_READBACK_RACE");
    if (race != NULL && strcmp(race, "fifo") == 0) {
        if (unlinkat(parent_fd, name, 0) < 0 ||
            mkfifoat(parent_fd, name, 0600) < 0) {
            return -1;
        }
        if ((flags & O_NONBLOCK) == 0) {
            errno = EDEADLK;
            return -1;
        }
    }
#endif
    return openat(parent_fd, name, flags);
}

static bool safe_component(const char *part) {
    return part[0] != '\0' && strcmp(part, ".") != 0 && strcmp(part, "..") != 0;
}

static struct path_parts split_relative(const char *path) {
    struct path_parts result = {0};
    size_t length = strlen(path);
    if (length == 0 || path[0] == '/' || path[length - 1] == '/' || strstr(path, "//")) {
        errno = EINVAL;
        fail("relative path validation");
    }

    result.storage = strdup(path);
    result.items = calloc(length / 2 + 2, sizeof(char *));
    if (result.storage == NULL || result.items == NULL) {
        fail("allocate path");
    }

    char *save = NULL;
    for (char *part = strtok_r(result.storage, "/", &save); part != NULL;
         part = strtok_r(NULL, "/", &save)) {
        if (!safe_component(part)) {
            errno = EINVAL;
            fail("relative path validation");
        }
        result.items[result.count++] = part;
    }
    if (result.count == 0) {
        errno = EINVAL;
        fail("relative path validation");
    }
    return result;
}

static int open_absolute_directory(const char *path) {
    if (path[0] != '/' || path[1] == '\0' || strstr(path, "//") != NULL) {
        errno = EINVAL;
        fail("absolute directory validation");
    }

    char *storage = strdup(path + 1);
    if (storage == NULL) {
        fail("allocate absolute path");
    }
    int current = open("/", DIRECTORY_OPEN_FLAGS | O_DIRECTORY | O_CLOEXEC);
    if (current < 0) {
        fail("open filesystem root");
    }

    char *save = NULL;
    for (char *part = strtok_r(storage, "/", &save); part != NULL;
         part = strtok_r(NULL, "/", &save)) {
        if (!safe_component(part)) {
            errno = EINVAL;
            fail("absolute path validation");
        }
        int next = openat(current, part,
                          DIRECTORY_OPEN_FLAGS | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (next < 0) {
            fail("open no-follow directory component");
        }
        close(current);
        current = next;
    }
    free(storage);
    return current;
}

static int open_relative_directory(int root_fd, const struct path_parts *path,
                                   size_t count, bool create) {
    int current = dup(root_fd);
    if (current < 0) {
        fail("duplicate selected-root descriptor");
    }

    for (size_t index = 0; index < count; index++) {
        if (create && mkdirat(current, path->items[index], 0755) < 0 && errno != EEXIST) {
            fail("create selected-root directory");
        }
        int next = openat(current, path->items[index],
                          DIRECTORY_OPEN_FLAGS | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (next < 0) {
            fail("open no-follow selected-root directory");
        }
        close(current);
        current = next;
    }
    return current;
}

static void require_link_target(int parent_fd, const char *name, const char *expected) {
    char target[256];
    ssize_t length = readlinkat(parent_fd, name, target, sizeof(target) - 1);
    if (length < 0) {
        fail("read reviewed shared-storage alias");
    }
    if ((size_t)length >= sizeof(target) - 1) {
        errno = ENAMETOOLONG;
        fail("reviewed shared-storage alias validation");
    }
    target[length] = '\0';
    if (strcmp(target, expected) != 0) {
        errno = ESTALE;
        fail("reviewed shared-storage alias changed");
    }
}

static void verify_shared_storage_alias_chain(void) {
    int root = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (root < 0) {
        fail("open filesystem root for alias validation");
    }
    require_link_target(root, "sdcard", "/storage/self/primary");
    close(root);

    int self = open_absolute_directory("/storage/self");
    require_link_target(self, "primary", "/storage/emulated/0");
    close(self);

    int shared_root = open_absolute_directory("/storage/emulated/0");
    close(shared_root);
}

static void verify_binding_canonical_path(const char *canonical_path, const char *expected) {
    if (strcmp(canonical_path, expected) != 0) {
        errno = ESTALE;
        fail("reviewed canonical destination changed");
    }
}

/* Resolve only the reviewed Android shared-storage aliases; descendants stay no-follow. */
static int open_reviewed_selected_root(const char *path, const char *canonical_path) {
    static const char sdcard_prefix[] = "/sdcard/";
    static const char primary_prefix[] = "/storage/self/primary/";
    static const char emulated_prefix[] = "/storage/emulated/0/";
    static const char canonical_base[] = "/storage/emulated/0";
    const char *suffix = NULL;

    if (strncmp(path, sdcard_prefix, sizeof(sdcard_prefix) - 1) == 0) {
        suffix = path + sizeof(sdcard_prefix) - 1;
    } else if (strncmp(path, primary_prefix, sizeof(primary_prefix) - 1) == 0) {
        suffix = path + sizeof(primary_prefix) - 1;
    } else if (strcmp(path, "/sdcard") == 0 ||
               strcmp(path, "/storage/self/primary") == 0) {
        suffix = "";
    } else {
        verify_binding_canonical_path(canonical_path, path);
        if (strcmp(path, canonical_base) == 0 ||
            strncmp(path, emulated_prefix, sizeof(emulated_prefix) - 1) == 0) {
            verify_shared_storage_alias_chain();
        }
        return open_absolute_directory(path);
    }

    verify_shared_storage_alias_chain();
    char expected[4096];
    int length = suffix[0] == '\0'
                     ? snprintf(expected, sizeof(expected), "%s", canonical_base)
                     : snprintf(expected, sizeof(expected), "%s/%s", canonical_base, suffix);
    if (length < 0 || (size_t)length >= sizeof(expected)) {
        errno = ENAMETOOLONG;
        fail("reviewed canonical destination validation");
    }
    verify_binding_canonical_path(canonical_path, expected);

    int shared_root = open_absolute_directory(canonical_base);
    if (suffix[0] == '\0') {
        return shared_root;
    }
    struct path_parts relative = split_relative(suffix);
    int selected = open_relative_directory(shared_root, &relative, relative.count, false);
    close(shared_root);
    free(relative.items);
    free(relative.storage);
    return selected;
}

static int open_relative_parent(int root_fd, struct path_parts *path) {
    if (path->count == 1) {
        int parent = dup(root_fd);
        if (parent < 0) {
            fail("duplicate selected-root descriptor");
        }
        return parent;
    }
    return open_relative_directory(root_fd, path, path->count - 1, false);
}

static int open_relative_parent_optional(int root_fd, const struct path_parts *path) {
    if (path->count == 0) {
        errno = EINVAL;
        return -1;
    }
    int parent = dup(root_fd);
    if (parent < 0) {
        return -1;
    }
    for (size_t index = 0; index + 1 < path->count; index++) {
        int child = openat(parent, path->items[index],
                           O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (child < 0) {
            int saved_errno = errno;
            if (saved_errno == ENOENT) {
                struct stat component_status;
                if (fstatat(parent, path->items[index], &component_status,
                            AT_SYMLINK_NOFOLLOW) == 0) {
                    saved_errno = ENOTDIR;
                } else if (errno != ENOENT) {
                    saved_errno = errno;
                }
            }
            close(parent);
            errno = saved_errno;
            return -1;
        }
        struct stat child_status;
        if (fstat(child, &child_status) < 0) {
            int saved_errno = errno;
            close(child);
            close(parent);
            errno = saved_errno;
            return -1;
        }
        if (!S_ISDIR(child_status.st_mode)) {
            close(child);
            close(parent);
            errno = ENOTDIR;
            return -1;
        }
        close(parent);
        parent = child;
    }
    return parent;
}

static int open_relative_parent_create(int root_fd, const struct path_parts *path) {
    if (path->count == 0) {
        errno = EINVAL;
        fail("invalid selected-root file path");
    }
    int parent = dup(root_fd);
    if (parent < 0) {
        fail("duplicate selected-root descriptor for parent creation");
    }
    for (size_t index = 0; index + 1 < path->count; index++) {
        int child = openat(parent, path->items[index],
                           O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (child < 0 && errno == ENOENT) {
            if (mkdirat(parent, path->items[index], 0755) < 0 && errno != EEXIST) {
                close(parent);
                fail("create selected-root parent directory");
            }
            sync_directory(parent, "flush selected-root parent creation");
            child = openat(parent, path->items[index],
                           O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        }
        if (child < 0) {
            close(parent);
            fail("open selected-root parent without links");
        }
        struct stat child_status;
        if (fstat(child, &child_status) < 0 || !S_ISDIR(child_status.st_mode)) {
            close(child);
            close(parent);
            errno = ENOTDIR;
            fail("validate selected-root parent directory");
        }
        close(parent);
        parent = child;
    }
    return parent;
}

static void verify_selected_identity(int root_fd, const char *selected) {
    char *separator = strchr(selected, ':');
    if (separator == NULL) {
        errno = EINVAL;
        fail("reviewed destination identity validation");
    }

    char device_text[32];
    size_t device_length = (size_t)(separator - selected);
    if (device_length == 0 || device_length >= sizeof(device_text)) {
        errno = EINVAL;
        fail("reviewed destination device validation");
    }
    memcpy(device_text, selected, device_length);
    device_text[device_length] = '\0';
    char *device_end = NULL;
    char *inode_end = NULL;
    uintmax_t expected_device = strtoumax(device_text, &device_end, 10);
    uintmax_t expected_inode = strtoumax(separator + 1, &inode_end, 10);
    if (device_end == device_text || *device_end != '\0' || inode_end == separator + 1 ||
        *inode_end != '\0') {
        errno = EINVAL;
        fail("reviewed destination identity parsing");
    }

    struct stat actual;
    if (fstat(root_fd, &actual) < 0) {
        fail("inspect selected-root descriptor");
    }
    if ((uintmax_t)actual.st_dev != expected_device ||
        (uintmax_t)actual.st_ino != expected_inode) {
        errno = ESTALE;
        fail("selected-root identity changed after review");
    }
}

static void stale_entry(void) {
    errno = ESTALE;
    fail("reviewed destination entry changed after review");
}

static void verify_entry_identity(const struct stat *status, const char *identity) {
    const char *separator = strchr(identity, ':');
    if (separator == NULL || strchr(separator + 1, ':') != NULL) {
        errno = EINVAL;
        fail("reviewed destination entry identity validation");
    }
    char device_text[32];
    size_t device_length = (size_t)(separator - identity);
    if (device_length == 0 || device_length >= sizeof(device_text)) {
        errno = EINVAL;
        fail("reviewed destination entry device validation");
    }
    memcpy(device_text, identity, device_length);
    device_text[device_length] = '\0';
    char *device_end = NULL;
    char *inode_end = NULL;
    uintmax_t expected_device = strtoumax(device_text, &device_end, 10);
    uintmax_t expected_inode = strtoumax(separator + 1, &inode_end, 10);
    if (device_end == device_text || *device_end != '\0' || inode_end == separator + 1 ||
        *inode_end != '\0') {
        errno = EINVAL;
        fail("reviewed destination entry identity parsing");
    }
    if ((uintmax_t)status->st_dev != expected_device ||
        (uintmax_t)status->st_ino != expected_inode) {
        stale_entry();
    }
}

static void sha256_from_fd(int file_fd, char output[65]) {
    int descriptors[2];
    if (pipe(descriptors) < 0) {
        fail("create reviewed-entry digest pipe");
    }
    pid_t child = fork();
    if (child < 0) {
        close(descriptors[0]);
        close(descriptors[1]);
        fail("start reviewed-entry digest process");
    }
    if (child == 0) {
        close(descriptors[0]);
        if (dup2(file_fd, STDIN_FILENO) < 0 ||
            dup2(descriptors[1], STDOUT_FILENO) < 0) {
            _exit(126);
        }
        close(descriptors[1]);
        execlp("sha256sum", "sha256sum", (char *)NULL);
        _exit(127);
    }

    close(descriptors[1]);
    char digest_output[128];
    size_t used = 0;
    while (used < sizeof(digest_output) - 1) {
        ssize_t count = read(descriptors[0], digest_output + used,
                             sizeof(digest_output) - 1 - used);
        if (count == 0) {
            break;
        }
        if (count < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(descriptors[0]);
            fail("read reviewed-entry digest");
        }
        used += (size_t)count;
    }
    close(descriptors[0]);
    digest_output[used] = '\0';

    int status = 0;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) {
            fail("wait for reviewed-entry digest");
        }
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0 || used < 64) {
        errno = EIO;
        fail("compute reviewed-entry digest");
    }
    memcpy(output, digest_output, 64);
    output[64] = '\0';
}

#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
static int exchange_entries(int directory_fd, const char *first,
                            const char *second) {
#if defined(__APPLE__)
    return renameatx_np(directory_fd, first, directory_fd, second, RENAME_SWAP);
#elif defined(__linux__) && defined(SYS_renameat2)
    return (int)syscall(SYS_renameat2, directory_fd, first, directory_fd,
                        second, 2U);
#else
    (void)directory_fd;
    (void)first;
    (void)second;
    errno = ENOTSUP;
    return -1;
#endif
}
#endif

static int exchange_entries_between(int source_directory_fd, const char *source,
                                    int destination_directory_fd,
                                    const char *destination) {
#if defined(__APPLE__)
    return renameatx_np(source_directory_fd, source, destination_directory_fd,
                        destination, RENAME_SWAP);
#elif defined(__linux__) && defined(SYS_renameat2)
    return (int)syscall(SYS_renameat2, source_directory_fd, source,
                        destination_directory_fd, destination, 2U);
#else
    (void)source_directory_fd;
    (void)source;
    (void)destination_directory_fd;
    (void)destination;
    errno = ENOTSUP;
    return -1;
#endif
}

static int rename_without_replacement_between(int source_directory_fd,
                                              const char *source,
                                              int destination_directory_fd,
                                              const char *destination) {
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    const char *fail_probe =
        getenv("EMU_CHEF_TEST_FAIL_NOREPLACE_CAPABILITY_PROBE");
    if (fail_probe != NULL &&
        strstr(source, "-noreplace-source") != NULL &&
        strstr(destination, "-noreplace-target") != NULL) {
        errno = EOPNOTSUPP;
        return -1;
    }
#endif
#if defined(__APPLE__)
    return renameatx_np(source_directory_fd, source, destination_directory_fd,
                        destination, RENAME_EXCL);
#elif defined(__linux__) && defined(SYS_renameat2)
    return (int)syscall(SYS_renameat2, source_directory_fd, source,
                        destination_directory_fd, destination, 1U);
#else
    (void)source_directory_fd;
    (void)source;
    (void)destination_directory_fd;
    (void)destination;
    errno = ENOTSUP;
    return -1;
#endif
}

static void hex_encode(const char *input, char *output, size_t output_size) {
    static const char digits[] = "0123456789abcdef";
    size_t input_length = strlen(input);
    if (input_length > (output_size - 1) / 2) {
        errno = EOVERFLOW;
        fail("encode operation status path");
    }
    for (size_t index = 0; index < input_length; index++) {
        unsigned char byte = (unsigned char)input[index];
        output[index * 2] = digits[byte >> 4];
        output[index * 2 + 1] = digits[byte & 0x0f];
    }
    output[input_length * 2] = '\0';
}

static bool entry_matches_open_file(int parent_fd, const char *name,
                                    int expected_fd) {
    struct stat entry_status;
    struct stat expected_status;
    if (fstatat(parent_fd, name, &entry_status, AT_SYMLINK_NOFOLLOW) < 0 ||
        fstat(expected_fd, &expected_status) < 0) {
        return false;
    }
    return S_ISREG(entry_status.st_mode) && S_ISREG(expected_status.st_mode) &&
           entry_status.st_dev == expected_status.st_dev &&
           entry_status.st_ino == expected_status.st_ino;
}

static bool open_file_matches_digest(int file_fd, const char *expected_digest) {
    char actual_digest[65];
    if (lseek(file_fd, 0, SEEK_SET) < 0) {
        return false;
    }
    sha256_from_fd(file_fd, actual_digest);
    return strcmp(actual_digest, expected_digest) == 0;
}

static void verify_entry_precondition(int parent_fd, const char *name,
                                      const char *expected) {
    if (strcmp(expected, "absent") == 0) {
        struct stat status;
        if (fstatat(parent_fd, name, &status, AT_SYMLINK_NOFOLLOW) == 0) {
            stale_entry();
        }
        if (errno != ENOENT) {
            fail("inspect reviewed destination entry");
        }
        return;
    }

    struct stat status;
    if (fstatat(parent_fd, name, &status, AT_SYMLINK_NOFOLLOW) < 0) {
        if (errno == ENOENT) {
            stale_entry();
        }
        fail("inspect reviewed destination entry");
    }

    if (strncmp(expected, "directory|", 10) == 0) {
        if (!S_ISDIR(status.st_mode)) {
            stale_entry();
        }
        verify_entry_identity(&status, expected + 10);
        return;
    }

    if (strncmp(expected, "file|", 5) != 0) {
        errno = EINVAL;
        fail("reviewed destination entry precondition validation");
    }
    const char *identity = expected + 5;
    const char *separator = strchr(identity, '|');
    if (separator == NULL || !S_ISREG(status.st_mode)) {
        stale_entry();
    }
    size_t identity_length = (size_t)(separator - identity);
    if (identity_length == 0 || identity_length >= 96) {
        errno = EINVAL;
        fail("reviewed destination file identity validation");
    }
    char identity_text[96];
    memcpy(identity_text, identity, identity_length);
    identity_text[identity_length] = '\0';
    verify_entry_identity(&status, identity_text);

    const char *expected_digest = separator + 1;
    if (strlen(expected_digest) != 64) {
        errno = EINVAL;
        fail("reviewed destination file digest validation");
    }
    int file_fd = openat(parent_fd, name, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (file_fd < 0) {
        if (errno == ENOENT || errno == ELOOP) {
            stale_entry();
        }
        fail("open reviewed destination file");
    }
    struct stat opened_status;
    if (fstat(file_fd, &opened_status) < 0) {
        close(file_fd);
        fail("inspect reviewed destination file");
    }
    if (opened_status.st_dev != status.st_dev || opened_status.st_ino != status.st_ino) {
        close(file_fd);
        stale_entry();
    }
    char actual_digest[65];
    sha256_from_fd(file_fd, actual_digest);
    close(file_fd);
    if (strcmp(actual_digest, expected_digest) != 0) {
        stale_entry();
    }
}

/* Ensures a directory entry beneath an already-open parent. */
static void ensure_directory_entry(int parent, const char *leaf, const char *expected) {
    if (strcmp(expected, "absent") == 0) {
        verify_entry_precondition(parent, leaf, expected);
        if (mkdirat(parent, leaf, 0755) < 0) {
            fail("create selected-root directory");
        }
        sync_directory(parent, "flush selected-root parent after directory creation");
    } else if (strncmp(expected, "directory|", 10) == 0) {
        verify_entry_precondition(parent, leaf, expected);
    } else {
        errno = EINVAL;
        fail("selected-root directory precondition validation");
    }
    int directory = openat(parent, leaf,
                           DIRECTORY_OPEN_FLAGS | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (directory < 0) {
        fail("open selected-root directory after validation");
    }
    close(directory);
}

static void ensure_directory(int root_fd, const char *relative, const char *expected) {
    struct path_parts path = split_relative(relative);
    int parent = open_relative_parent(root_fd, &path);
    ensure_directory_entry(parent, path.items[path.count - 1], expected);
    close(parent);
    free(path.items);
    free(path.storage);
}

/* Creates missing ancestors for a directory publication after its matching COMMIT. */
static void publish_directory_with_missing_parents(int root_fd, const char *relative,
                                                    const char *expected) {
    if (strcmp(expected, "absent") != 0) {
        errno = EINVAL;
        fail("directory publication requires an absent target");
    }
    struct path_parts path = split_relative(relative);
    /* Check existing path components before creating any missing parent. */
    int existing_parent = open_relative_parent_optional(root_fd, &path);
    if (existing_parent >= 0) {
        verify_entry_precondition(existing_parent, path.items[path.count - 1], expected);
        close(existing_parent);
    } else if (errno != ENOENT) {
        fail("inspect no-follow selected-root directory parent");
    }
    int parent = open_relative_parent_create(root_fd, &path);
    ensure_directory_entry(parent, path.items[path.count - 1], expected);
    close(parent);
    free(path.items);
    free(path.storage);
}

static void remove_entry(int root_fd, const char *relative, bool directory,
                         const char *expected) {
    struct path_parts path = split_relative(relative);
    int parent = open_relative_parent(root_fd, &path);
    struct stat status;
    if (fstatat(parent, path.items[path.count - 1], &status, AT_SYMLINK_NOFOLLOW) < 0) {
        fail("inspect selected-root entry");
    }
    if (directory ? !S_ISDIR(status.st_mode) : !S_ISREG(status.st_mode)) {
        errno = EINVAL;
        fail("selected-root entry type changed after review");
    }
    verify_entry_precondition(parent, path.items[path.count - 1], expected);
    if (unlinkat(parent, path.items[path.count - 1], directory ? AT_REMOVEDIR : 0) < 0) {
        fail("remove selected-root entry");
    }
    sync_directory(parent, "flush selected-root directory after removal");
    close(parent);
    free(path.items);
    free(path.storage);
}

static int valid_operation_id(const char *operation_id);
static void await_operation_commit(const char *operation_id);

static int write_all_status(int descriptor, const char *bytes, size_t length) {
    size_t offset = 0;
    while (offset < length) {
        ssize_t count = write(descriptor, bytes + offset, length - offset);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            return -1;
        }
        offset += (size_t)count;
    }
    return 0;
}

static int flush_status_directory(int directory_fd) {
    int readable = openat(directory_fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (readable < 0) {
        return -1;
    }
    int result = fsync(readable);
    int saved_errno = errno;
    close(readable);
    errno = saved_errno;
    return result;
}

static bool entry_matches_stat(int directory_fd, const char *name,
                               const struct stat *expected) {
    struct stat actual;
    return fstatat(directory_fd, name, &actual, AT_SYMLINK_NOFOLLOW) == 0 &&
           S_ISREG(actual.st_mode) && actual.st_dev == expected->st_dev &&
           actual.st_ino == expected->st_ino;
}

struct rename_probe_entry {
    struct stat identity;
    bool created;
    bool identity_valid;
};

static int unlink_owned_probe_entry(
    int directory_fd, const char *name,
    const struct rename_probe_entry *entries, size_t entry_count) {
    struct stat actual;
    if (fstatat(directory_fd, name, &actual, AT_SYMLINK_NOFOLLOW) < 0) {
        return errno == ENOENT ? 0 : -1;
    }
    if (!S_ISREG(actual.st_mode)) {
        errno = ESTALE;
        return -1;
    }
    bool owned = false;
    for (size_t index = 0; index < entry_count; index++) {
        if (entries[index].created && entries[index].identity_valid &&
            actual.st_dev == entries[index].identity.st_dev &&
            actual.st_ino == entries[index].identity.st_ino) {
            owned = true;
            break;
        }
    }
    if (!owned) {
        errno = ESTALE;
        return -1;
    }
    return unlinkat(directory_fd, name, 0);
}

/* Keep changed or unrecognized entries; remove only files this probe created. */
static int cleanup_rename_capability_probe(
    int probe_parent_fd, int recovery_fd, int probe_fd,
    const char *probe_directory_name, bool probe_directory_created,
    bool probe_directory_identity_valid,
    const struct stat *probe_directory_identity,
    const char *const probe_names[], size_t probe_name_count,
    const char *const recovery_names[], size_t recovery_name_count,
    const struct rename_probe_entry *entries, size_t entry_count) {
    int first_error = 0;
    if (probe_fd >= 0) {
        for (size_t index = 0; index < probe_name_count; index++) {
            if (unlink_owned_probe_entry(probe_parent_fd, probe_names[index],
                                         entries, entry_count) < 0 &&
                first_error == 0) {
                first_error = errno;
            }
            if (unlink_owned_probe_entry(recovery_fd, probe_names[index],
                                         entries, entry_count) < 0 &&
                first_error == 0) {
                first_error = errno;
            }
        }
    }
    for (size_t index = 0; index < recovery_name_count; index++) {
        if (unlink_owned_probe_entry(recovery_fd, recovery_names[index],
                                     entries, entry_count) < 0 &&
            first_error == 0) {
            first_error = errno;
        }
        if (unlink_owned_probe_entry(probe_parent_fd, recovery_names[index],
                                     entries, entry_count) < 0 &&
            first_error == 0) {
            first_error = errno;
        }
    }
    if (probe_fd >= 0 && flush_status_directory(probe_fd) < 0 &&
        first_error == 0) {
        first_error = errno;
    }
    if (flush_status_directory(recovery_fd) < 0 && first_error == 0) {
        first_error = errno;
    }
    if (probe_fd >= 0 && close(probe_fd) < 0 && first_error == 0) {
        first_error = errno;
    }

    if (probe_directory_created) {
        struct stat actual_directory;
        if (!probe_directory_identity_valid ||
            fstatat(probe_parent_fd, probe_directory_name,
                    &actual_directory, AT_SYMLINK_NOFOLLOW) < 0) {
            if (first_error == 0) {
                first_error = errno == 0 ? ESTALE : errno;
            }
        } else if (!S_ISDIR(actual_directory.st_mode) ||
                   actual_directory.st_dev != probe_directory_identity->st_dev ||
                   actual_directory.st_ino != probe_directory_identity->st_ino) {
            if (first_error == 0) {
                first_error = ESTALE;
            }
        } else if (unlinkat(probe_parent_fd, probe_directory_name,
                            AT_REMOVEDIR) < 0 &&
                   first_error == 0) {
            first_error = errno;
        } else if (flush_status_directory(probe_parent_fd) < 0 &&
                   first_error == 0) {
            first_error = errno;
        }
    }
    if (first_error != 0) {
        errno = first_error;
        return -1;
    }
    return 0;
}

static bool recovery_directory_metadata_is_safe(const struct stat *parent_status,
                                                const struct stat *recovery_status) {
    if (!S_ISDIR(recovery_status->st_mode)) {
        return false;
    }
#if defined(__ANDROID__) || defined(EMUCHEF_COPY_COMMIT_HELPER_TEST_SHARED_STORAGE)
    /* Android's FUSE storage view maps shell-created entries to the app-owned parent. */
    mode_t parent_mode = parent_status->st_mode & 07777;
    mode_t recovery_mode = recovery_status->st_mode & 07777;
    return recovery_status->st_uid == parent_status->st_uid &&
           recovery_status->st_gid == parent_status->st_gid &&
           (recovery_mode & (mode_t)~parent_mode) == 0 &&
           (recovery_mode & 0007) == 0;
#else
    (void)parent_status;
    return recovery_status->st_uid == getuid() &&
           (recovery_status->st_mode & 077) == 0;
#endif
}

static bool recovery_owner_metadata_is_safe(const struct stat *recovery_status,
                                            const struct stat *owner_status) {
    if (!S_ISREG(owner_status->st_mode)) {
        return false;
    }
#if defined(__ANDROID__) || defined(EMUCHEF_COPY_COMMIT_HELPER_TEST_SHARED_STORAGE)
    mode_t recovery_mode = recovery_status->st_mode & 0777;
    mode_t owner_mode = owner_status->st_mode & 07777;
    return owner_status->st_uid == recovery_status->st_uid &&
           owner_status->st_gid == recovery_status->st_gid &&
           (owner_mode & (mode_t)~(recovery_mode & 0666)) == 0 &&
           (owner_mode & 0007) == 0 &&
           (owner_mode & 0400) != 0 &&
           (owner_mode & 0111) == 0;
#else
    (void)recovery_status;
    return owner_status->st_uid == getuid() &&
           (owner_status->st_mode & 077) == 0 &&
           (owner_status->st_mode & 0400) != 0 &&
           (owner_status->st_mode & 0111) == 0;
#endif
}

static int open_recovery_directory(int root_fd, const char *relative,
                                   const char *owner_id,
                                   const char *selected_identity) {
    if (!valid_operation_id(owner_id) || relative[0] == '\0') {
        errno = EINVAL;
        fail("invalid reviewed ROM recovery owner");
    }
    struct path_parts path = split_relative(relative);
    int parent = open_relative_parent_create(root_fd, &path);
    const char *leaf = path.items[path.count - 1];
    struct stat parent_status;
    if (fstat(parent, &parent_status) < 0 || !S_ISDIR(parent_status.st_mode)) {
        close(parent);
        free(path.items);
        free(path.storage);
        errno = ENOTDIR;
        fail("inspect operation recovery parent");
    }
    struct stat entry_status;
    bool created = false;
    if (fstatat(parent, leaf, &entry_status, AT_SYMLINK_NOFOLLOW) < 0) {
        if (errno != ENOENT || mkdirat(parent, leaf, 0700) < 0) {
            close(parent);
            free(path.items);
            free(path.storage);
            fail("create operation recovery directory");
        }
        sync_directory(parent, "flush operation recovery directory creation");
        created = true;
    } else if (!S_ISDIR(entry_status.st_mode)) {
        close(parent);
        free(path.items);
        free(path.storage);
        errno = EINVAL;
        fail("operation recovery path is not a directory");
    }
    int recovery_fd = openat(parent, leaf,
                             O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (recovery_fd < 0) {
        close(parent);
        free(path.items);
        free(path.storage);
        fail("open operation recovery directory");
    }
    struct stat recovery_status;
    if (fstat(recovery_fd, &recovery_status) < 0 ||
        !recovery_directory_metadata_is_safe(&parent_status, &recovery_status)) {
        close(recovery_fd);
        close(parent);
        free(path.items);
        free(path.storage);
        errno = EPERM;
        fail("validate operation recovery directory ownership");
    }

    char expected[384];
    int expected_length = snprintf(expected, sizeof(expected), "RECOVERY 1 %s %s\n",
                                   owner_id, selected_identity);
    if (expected_length <= 0 || (size_t)expected_length >= sizeof(expected)) {
        close(recovery_fd);
        close(parent);
        free(path.items);
        free(path.storage);
        errno = EOVERFLOW;
        fail("format operation recovery owner record");
    }
    if (created) {
        int owner_fd = openat(recovery_fd, ".owner.v1",
                              O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW |
                                  O_CLOEXEC,
                              0600);
        struct stat owner_status;
        if (owner_fd < 0 || fstat(owner_fd, &owner_status) < 0 ||
            !recovery_owner_metadata_is_safe(&recovery_status, &owner_status) ||
            write_all_status(owner_fd, expected, (size_t)expected_length) < 0 ||
            fsync(owner_fd) < 0) {
            if (owner_fd >= 0) {
                close(owner_fd);
            }
            close(recovery_fd);
            close(parent);
            free(path.items);
            free(path.storage);
            fail("persist operation recovery owner record");
        }
        close(owner_fd);
        sync_directory(recovery_fd, "flush operation recovery owner record");
    } else {
        int owner_fd = openat(recovery_fd, ".owner.v1", O_RDONLY | O_NOFOLLOW |
                                                           O_CLOEXEC);
        struct stat owner_status;
        char actual[384];
        size_t used = 0;
        if (owner_fd < 0 || fstat(owner_fd, &owner_status) < 0 ||
            !recovery_owner_metadata_is_safe(&recovery_status, &owner_status) ||
            owner_status.st_size != expected_length) {
            if (owner_fd >= 0) {
                close(owner_fd);
            }
            close(recovery_fd);
            close(parent);
            free(path.items);
            free(path.storage);
            errno = EINVAL;
            fail("validate operation recovery owner record");
        }
        while (used < (size_t)owner_status.st_size) {
            ssize_t count = read(owner_fd, actual + used,
                                 (size_t)owner_status.st_size - used);
            if (count < 0 && errno == EINTR) {
                continue;
            }
            if (count <= 0) {
                close(owner_fd);
                close(recovery_fd);
                close(parent);
                free(path.items);
                free(path.storage);
                errno = EIO;
                fail("read operation recovery owner record");
            }
            used += (size_t)count;
        }
        close(owner_fd);
        if (memcmp(actual, expected, used) != 0) {
            close(recovery_fd);
            close(parent);
            free(path.items);
            free(path.storage);
            errno = ESTALE;
            fail("operation recovery owner identity changed");
        }
    }
    close(parent);
    free(path.items);
    free(path.storage);
    return recovery_fd;
}

static int create_probe_file(int directory_fd, const char *name,
                             const char *contents,
                             struct rename_probe_entry *entry) {
    entry->created = false;
    entry->identity_valid = false;
    int descriptor = openat(directory_fd, name,
                            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW |
                                O_CLOEXEC,
                            0600);
    if (descriptor < 0) {
        return -1;
    }
    entry->created = true;
    if (fstat(descriptor, &entry->identity) < 0 ||
        !S_ISREG(entry->identity.st_mode)) {
        int saved_errno = errno == 0 ? EINVAL : errno;
        close(descriptor);
        errno = saved_errno;
        return -1;
    }
    entry->identity_valid = true;
    int result = write_all_status(descriptor, contents, strlen(contents));
    if (result == 0) {
        result = fsync(descriptor);
    }
    int saved_errno = errno;
    if (close(descriptor) < 0 && result == 0) {
        result = -1;
        saved_errno = errno;
    }
    errno = saved_errno;
    return result;
}

static bool read_exact_file_at(int directory_fd, const char *name,
                               const char *expected) {
    int descriptor = openat(directory_fd, name, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (descriptor < 0) {
        return false;
    }
    struct stat status;
    char contents[256];
    if (fstat(descriptor, &status) < 0 || !S_ISREG(status.st_mode) ||
        status.st_size < 0 || (size_t)status.st_size >= sizeof(contents)) {
        close(descriptor);
        return false;
    }
    size_t used = 0;
    while (used < (size_t)status.st_size) {
        ssize_t count = read(descriptor, contents + used,
                             (size_t)status.st_size - used);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            close(descriptor);
            return false;
        }
        used += (size_t)count;
    }
    close(descriptor);
    return used == strlen(expected) && memcmp(contents, expected, used) == 0;
}

static int ensure_rename_capabilities(int destination_parent_fd,
                                     int recovery_fd,
                                     const char *operation_id) {
    struct stat destination_directory_status;
    struct stat recovery_directory_status;
    if (fstat(destination_parent_fd, &destination_directory_status) < 0 ||
        fstat(recovery_fd, &recovery_directory_status) < 0 ||
        !S_ISDIR(destination_directory_status.st_mode) ||
        !S_ISDIR(recovery_directory_status.st_mode) ||
        destination_directory_status.st_dev != recovery_directory_status.st_dev) {
        errno = EXDEV;
        fail("ROM destination and recovery directories are not on one filesystem");
    }
    /* Reuse capability results for the same destination and recovery filesystems. */
    char marker_name[192];
    int marker_name_length = snprintf(marker_name, sizeof(marker_name),
                                      ".capabilities-%" PRIuMAX "-%" PRIuMAX ".v4",
                                      (uintmax_t)destination_directory_status.st_dev,
                                      (uintmax_t)recovery_directory_status.st_dev);
    if (marker_name_length <= 0 || (size_t)marker_name_length >= sizeof(marker_name)) {
        errno = EOVERFLOW;
        fail("format rename capability record");
    }
    char marker_supported[160];
    char marker_unsupported[160];
    int supported_length = snprintf(marker_supported, sizeof(marker_supported),
                                    "CAPABILITIES 4 destination_fs=%" PRIuMAX
                                    " recovery_fs=%" PRIuMAX
                                    " exchange=1 noreplace=1\n",
                                    (uintmax_t)destination_directory_status.st_dev,
                                    (uintmax_t)recovery_directory_status.st_dev);
    int unsupported_length = snprintf(marker_unsupported, sizeof(marker_unsupported),
                                      "CAPABILITIES 4 destination_fs=%" PRIuMAX
                                      " recovery_fs=%" PRIuMAX
                                      " exchange=0 noreplace=1\n",
                                      (uintmax_t)destination_directory_status.st_dev,
                                      (uintmax_t)recovery_directory_status.st_dev);
    if (supported_length <= 0 ||
        (size_t)supported_length >= sizeof(marker_supported) ||
        unsupported_length <= 0 ||
        (size_t)unsupported_length >= sizeof(marker_unsupported)) {
        errno = EOVERFLOW;
        fail("format rename capability record contents");
    }
    struct stat marker_status;
    if (fstatat(recovery_fd, marker_name, &marker_status, AT_SYMLINK_NOFOLLOW) == 0) {
        if (!S_ISREG(marker_status.st_mode) ||
            (!read_exact_file_at(recovery_fd, marker_name, marker_supported) &&
             !read_exact_file_at(recovery_fd, marker_name, marker_unsupported))) {
            errno = EINVAL;
            fail("validate existing rename capability record");
        }
        return read_exact_file_at(recovery_fd, marker_name, marker_supported) ? 1 : 0;
    }
    if (errno != ENOENT) {
        fail("inspect rename capability record");
    }

    mark_operation_probe_pending();

    char exchange_source_name[192];
    char exchange_target_name[192];
    char noreplace_source_name[192];
    char noreplace_target_name[192];
    char occupied_source_name[192];
    int probe_name_lengths[] = {
        snprintf(exchange_source_name, sizeof(exchange_source_name),
                 ".rename-probe-%s-exchange-source", operation_id),
        snprintf(exchange_target_name, sizeof(exchange_target_name),
                 ".rename-probe-%s-exchange-target", operation_id),
        snprintf(noreplace_source_name, sizeof(noreplace_source_name),
                 ".rename-probe-%s-noreplace-source", operation_id),
        snprintf(noreplace_target_name, sizeof(noreplace_target_name),
                 ".rename-probe-%s-noreplace-target", operation_id),
        snprintf(occupied_source_name, sizeof(occupied_source_name),
                 ".rename-probe-%s-occupied-source", operation_id),
    };
    for (size_t index = 0;
         index < sizeof(probe_name_lengths) / sizeof(probe_name_lengths[0]);
         index++) {
        if (probe_name_lengths[index] <= 0 ||
            (size_t)probe_name_lengths[index] >= sizeof(exchange_source_name)) {
            errno = EOVERFLOW;
            fail("format operation-scoped rename probe names");
        }
    }
    const char *probe_names[] = {exchange_source_name, noreplace_source_name,
                                 occupied_source_name};
    const char *recovery_names[] = {exchange_target_name,
                                    noreplace_target_name};
    int probe_fd = -1;
    struct rename_probe_entry probe_entries[4] = {0};
    const char *probe_failure_action = NULL;
    probe_fd = openat(destination_parent_fd, ".",
                      O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (probe_fd < 0) {
        probe_failure_action = "open destination directory for rename probe";
        goto probe_failure;
    }
    struct stat opened_probe_directory;
    if (fstat(probe_fd, &opened_probe_directory) < 0) {
        probe_failure_action = "verify destination directory for rename probe";
        goto probe_failure;
    }
    if (!S_ISDIR(opened_probe_directory.st_mode) ||
        opened_probe_directory.st_dev != destination_directory_status.st_dev ||
        opened_probe_directory.st_ino != destination_directory_status.st_ino) {
        errno = ESTALE;
        probe_failure_action = "verify destination directory for rename probe";
        goto probe_failure;
    }

    if (create_probe_file(probe_fd, exchange_source_name, "exchange-source\n",
                          &probe_entries[0]) < 0) {
        probe_failure_action = "create rename exchange probe source";
        goto probe_failure;
    }
    if (create_probe_file(recovery_fd, exchange_target_name,
                          "exchange-target\n", &probe_entries[1]) < 0) {
        probe_failure_action = "create rename exchange probe target";
        goto probe_failure;
    }
    if (flush_status_directory(probe_fd) < 0) {
        probe_failure_action = "flush rename exchange probe source";
        goto probe_failure;
    }
    if (flush_status_directory(recovery_fd) < 0) {
        probe_failure_action = "flush rename exchange probe target";
        goto probe_failure;
    }
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    if (getenv("EMU_CHEF_TEST_EXIT_DURING_RENAME_PROBE") != NULL) {
        _exit(94);
    }
#endif
    struct stat exchange_source_status = probe_entries[0].identity;
    struct stat exchange_target_status = probe_entries[1].identity;
    if (!entry_matches_stat(probe_fd, exchange_source_name,
                            &exchange_source_status) ||
        !entry_matches_stat(recovery_fd, exchange_target_name,
                            &exchange_target_status) ||
        exchange_source_status.st_dev != exchange_target_status.st_dev) {
        errno = ESTALE;
        probe_failure_action = "validate rename exchange probe operands";
        goto probe_failure;
    }
    int exchange_supported = 0;
    if (exchange_entries_between(probe_fd, exchange_source_name, recovery_fd,
                                 exchange_target_name) == 0) {
        struct stat exchanged_source;
        struct stat exchanged_target;
        if (fstatat(probe_fd, exchange_source_name, &exchanged_source,
                    AT_SYMLINK_NOFOLLOW) < 0 ||
            fstatat(recovery_fd, exchange_target_name, &exchanged_target,
                    AT_SYMLINK_NOFOLLOW) < 0 ||
            exchanged_source.st_dev != exchange_target_status.st_dev ||
            exchanged_source.st_ino != exchange_target_status.st_ino ||
            exchanged_target.st_dev != exchange_source_status.st_dev ||
            exchanged_target.st_ino != exchange_source_status.st_ino ||
        exchange_entries_between(probe_fd, exchange_source_name, recovery_fd,
                                 exchange_target_name) < 0) {
            errno = ESTALE;
            probe_failure_action = "verify and restore rename exchange probe";
            goto probe_failure;
        }
        exchange_supported = 1;
    } else {
        int exchange_errno = errno;
        if (exchange_errno != EINVAL && exchange_errno != ENOSYS &&
            exchange_errno != EOPNOTSUPP && exchange_errno != ENOTSUP) {
            errno = exchange_errno;
            probe_failure_action = "probe rename exchange capability";
            goto probe_failure;
        }
    if (!entry_matches_stat(probe_fd, exchange_source_name,
                                &exchange_source_status) ||
        !entry_matches_stat(recovery_fd, exchange_target_name,
                                &exchange_target_status)) {
            errno = ESTALE;
            probe_failure_action = "verify unsupported rename exchange probe operands";
            goto probe_failure;
        }
    }

    if (create_probe_file(probe_fd, noreplace_source_name,
                          "noreplace-source\n",
                          &probe_entries[2]) < 0) {
        probe_failure_action = "create no-replace probe source";
        goto probe_failure;
    }
    struct stat noreplace_source_status = probe_entries[2].identity;
    if (!entry_matches_stat(probe_fd, noreplace_source_name,
                            &noreplace_source_status)) {
        errno = ESTALE;
        probe_failure_action = "inspect no-replace probe source";
        goto probe_failure;
    }
    if (rename_without_replacement_between(probe_fd, noreplace_source_name,
                                           recovery_fd,
                                           noreplace_target_name) < 0) {
        probe_failure_action = "probe successful no-replace publication";
        goto probe_failure;
    }
    struct stat noreplace_target_status;
    if (fstatat(recovery_fd, noreplace_target_name, &noreplace_target_status,
                AT_SYMLINK_NOFOLLOW) < 0 ||
        noreplace_target_status.st_dev != noreplace_source_status.st_dev ||
        noreplace_target_status.st_ino != noreplace_source_status.st_ino) {
        errno = ESTALE;
        probe_failure_action = "verify successful no-replace publication";
        goto probe_failure;
    }
    if (create_probe_file(probe_fd, occupied_source_name,
                          "occupied-source\n",
                          &probe_entries[3]) < 0) {
        probe_failure_action = "create occupied no-replace source";
        goto probe_failure;
    }
    struct stat occupied_source_status = probe_entries[3].identity;
    if (!entry_matches_stat(probe_fd, occupied_source_name,
                            &occupied_source_status)) {
        errno = ESTALE;
        probe_failure_action = "inspect occupied no-replace source";
        goto probe_failure;
    }
    errno = 0;
    int occupied_result = rename_without_replacement_between(
        probe_fd, occupied_source_name, recovery_fd, noreplace_target_name);
    int occupied_errno = errno;
    if (occupied_result == 0 || occupied_errno != EEXIST ||
        !entry_matches_stat(probe_fd, occupied_source_name,
                            &occupied_source_status) ||
        !entry_matches_stat(recovery_fd, noreplace_target_name,
                            &noreplace_target_status)) {
        errno = EINVAL;
        probe_failure_action = "verify occupied no-replace rejection";
        goto probe_failure;
    }
    if (rename_without_replacement_between(recovery_fd, noreplace_target_name,
                                           probe_fd,
                                           noreplace_source_name) < 0) {
        probe_failure_action = "restore no-replace capability probe entries";
        goto probe_failure;
    }
    if (cleanup_rename_capability_probe(
            destination_parent_fd, recovery_fd, probe_fd, "", false, false,
            NULL, probe_names,
            sizeof(probe_names) / sizeof(probe_names[0]), recovery_names,
            sizeof(recovery_names) / sizeof(recovery_names[0]), probe_entries,
            sizeof(probe_entries) / sizeof(probe_entries[0])) < 0) {
        current_operation_status.preserve_probe_pending = 1;
        fail("remove rename capability probe entries");
    }
    probe_fd = -1;

    const char *marker = exchange_supported ? marker_supported : marker_unsupported;
    size_t marker_length = exchange_supported ? (size_t)supported_length
                                               : (size_t)unsupported_length;
    int marker_fd = openat(recovery_fd, marker_name,
                           O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                           0600);
    if (marker_fd < 0 ||
        write_all_status(marker_fd, marker, marker_length) < 0 ||
        fsync(marker_fd) < 0) {
        if (marker_fd >= 0) {
            close(marker_fd);
        }
        fail("persist rename capability record");
    }
    close(marker_fd);
    sync_directory(recovery_fd, "flush rename capability record");
    mark_operation_probe_complete();
    return exchange_supported;
probe_failure: {
        int failure_errno = errno;
        if (cleanup_rename_capability_probe(
            destination_parent_fd, recovery_fd, probe_fd, "", false, false,
            NULL, probe_names,
            sizeof(probe_names) / sizeof(probe_names[0]), recovery_names,
            sizeof(recovery_names) / sizeof(recovery_names[0]), probe_entries,
                sizeof(probe_entries) / sizeof(probe_entries[0])) < 0) {
        current_operation_status.preserve_probe_pending = 1;
            fprintf(stderr,
                    "selected-root helper rename capability probe cleanup failed: %s\n",
                    strerror(errno));
        }
        errno = failure_errno;
        fail(probe_failure_action == NULL ? "probe rename capabilities"
                                          : probe_failure_action);
        return -1;
    }
}

static int write_operation_status(int initial) {
    struct operation_status *status = &current_operation_status;
    char line[2048];
    int length;
    if (status->version == 2) {
        char relative_hex[513];
        char recovery_hex[513];
        char staged_identity[64];
        char original_identity[64];
        hex_encode(status->relative_path, relative_hex, sizeof(relative_hex));
        hex_encode(status->recovery_path, recovery_hex, sizeof(recovery_hex));
        int staged_length = snprintf(staged_identity, sizeof(staged_identity),
                                     "%" PRIu64 ":%" PRIu64,
                                     status->staged_device, status->staged_inode);
        int original_length_text = snprintf(original_identity,
                                            sizeof(original_identity),
                                            "%" PRIu64 ":%" PRIu64,
                                            status->original_device,
                                            status->original_inode);
        if (staged_length <= 0 || (size_t)staged_length >= sizeof(staged_identity) ||
            original_length_text <= 0 ||
            (size_t)original_length_text >= sizeof(original_identity)) {
            errno = EOVERFLOW;
            return -1;
        }
        length = snprintf(
            line, sizeof(line),
            "STATUS 2 %s publish %s %s %s %s %" PRIu64 " %s %" PRIu64
            " %s %s %s %s %s %" PRIu64 " %s %s exchange=%d\n",
            status->operation_id, status->phase, relative_hex, recovery_hex,
            status->source_sha256, status->source_length,
            status->original_sha256, status->original_length,
            status->stage_name, staged_identity, status->original_name,
            original_identity, status->result_sha256, status->result_length,
            status->write_state, status->flush_state,
            status->exchange_supported);
    } else {
        length = snprintf(
            line, sizeof(line),
            "STATUS 1 %s %s %s %s %s %" PRIu64 " %s %" PRIu64
            " %s %" PRIu64 " %s %s\n",
            status->operation_id, status->action, status->phase,
            status->relative_path, status->source_sha256, status->source_length,
            status->original_sha256, status->original_length,
            status->result_sha256, status->result_length,
            status->write_state, status->flush_state);
    }
    if (length <= 0 || (size_t)length >= sizeof(line)) {
        errno = EOVERFLOW;
        return -1;
    }

    if (initial) {
        int descriptor = openat(status->stage_fd, status->status_name,
                                O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                                0600);
        if (descriptor < 0) {
            return -1;
        }
        int result = write_all_status(descriptor, line, (size_t)length);
        if (result == 0) {
            result = fsync(descriptor);
        }
        int saved_errno = errno;
        close(descriptor);
        errno = saved_errno;
        if (result < 0 || flush_status_directory(status->stage_fd) < 0) {
            return -1;
        }
        return 0;
    }

    char temporary[192];
    int temporary_length = snprintf(
        temporary, sizeof(temporary), ".%s.%ld.%u.tmp",
        status->status_name, (long)getpid(), status->update_sequence++);
    if (temporary_length <= 0 || (size_t)temporary_length >= sizeof(temporary)) {
        errno = EOVERFLOW;
        return -1;
    }
    int descriptor = openat(status->stage_fd, temporary,
                            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                            0600);
    if (descriptor < 0) {
        return -1;
    }
    int result = write_all_status(descriptor, line, (size_t)length);
    if (result == 0) {
        result = fsync(descriptor);
    }
    int saved_errno = errno;
    close(descriptor);
    errno = saved_errno;
    if (result < 0 || renameat(status->stage_fd, temporary,
                               status->stage_fd, status->status_name) < 0) {
        saved_errno = errno;
        unlinkat(status->stage_fd, temporary, 0);
        errno = saved_errno;
        return -1;
    }
    return flush_status_directory(status->stage_fd);
}

static void finalize_operation_status(void) {
    struct operation_status *status = &current_operation_status;
    if (!status->active) {
        return;
    }
    if (strcmp(status->phase, "complete") != 0 &&
        strcmp(status->phase, "aborted") != 0) {
        if (status->preserve_probe_pending) {
            /* Keep the durable probe intent for exact read-only recovery. */
        } else if (status->mutation_started) {
            snprintf(status->phase, sizeof(status->phase), "failed");
            snprintf(status->result_sha256, sizeof(status->result_sha256), "unknown");
            status->result_length = 0;
            snprintf(status->write_state, sizeof(status->write_state), "unknown");
            snprintf(status->flush_state, sizeof(status->flush_state), "unknown");
        } else {
            snprintf(status->phase, sizeof(status->phase), "aborted");
        }
        (void)write_operation_status(0);
    }
    close(status->stage_fd);
    status->stage_fd = -1;
    status->active = 0;
}

static void begin_operation_status(const char *stage_root, const char *operation_id,
                                  const char *action, const char *source_sha256,
                                  uint64_t source_length, const char *original_sha256,
                                  uint64_t original_length, const char *relative_path,
                                  const char *recovery_path) {
    struct operation_status *status = &current_operation_status;
    if (!valid_operation_id(operation_id) ||
        (strcmp(action, "create") != 0 && strcmp(action, "replace") != 0 &&
         strcmp(action, "publish") != 0) ||
        strlen(source_sha256) != 64 || strlen(original_sha256) > 64 ||
        relative_path[0] == '\0' || strlen(relative_path) >= sizeof(status->relative_path)) {
        errno = EINVAL;
        fail("invalid operation status identity");
    }
    status->stage_fd = open_absolute_directory(stage_root);
    status->version = strcmp(action, "publish") == 0 ? 2U : 1U;
    snprintf(status->operation_id, sizeof(status->operation_id), "%s", operation_id);
    snprintf(status->action, sizeof(status->action), "%s", action);
    snprintf(status->relative_path, sizeof(status->relative_path), "%s", relative_path);
    snprintf(status->source_sha256, sizeof(status->source_sha256), "%s", source_sha256);
    status->source_length = source_length;
    snprintf(status->original_sha256, sizeof(status->original_sha256), "%s", original_sha256);
    status->original_length = original_length;
    snprintf(status->phase, sizeof(status->phase), "ready");
    snprintf(status->result_sha256, sizeof(status->result_sha256), "unknown");
    status->result_length = 0;
    snprintf(status->write_state, sizeof(status->write_state), "none");
    snprintf(status->flush_state, sizeof(status->flush_state), "none");
    if (status->version == 2) {
        if (recovery_path == NULL || strlen(recovery_path) >= sizeof(status->recovery_path)) {
            errno = EINVAL;
            fail("invalid reviewed ROM recovery path");
        }
        snprintf(status->recovery_path, sizeof(status->recovery_path), "%s",
                 recovery_path);
        snprintf(status->stage_name, sizeof(status->stage_name), ".stage-%s",
                 operation_id);
        snprintf(status->original_name, sizeof(status->original_name),
                 ".original-%s", operation_id);
    }
    const char *version_suffix = status->version == 2 ? "v2" : "v1";
    int name_length = snprintf(status->status_name, sizeof(status->status_name),
                               ".operation-%s.%s", operation_id, version_suffix);
    if (name_length <= 0 || (size_t)name_length >= sizeof(status->status_name) ||
        write_operation_status(1) < 0) {
        fail("persist initial operation status");
    }
    status->active = 1;
    if (atexit(finalize_operation_status) != 0) {
        status->phase[0] = '\0';
        (void)write_operation_status(0);
        status->active = 0;
        close(status->stage_fd);
        status->stage_fd = -1;
        fail("register operation status finalizer");
    }
}

static void mark_operation_commit_pending(void) {
    struct operation_status *status = &current_operation_status;
    snprintf(status->phase, sizeof(status->phase), "commit_pending");
    if (write_operation_status(0) < 0) {
        fail("persist operation COMMIT status");
    }
}

static void mark_operation_probe_pending(void) {
    struct operation_status *status = &current_operation_status;
    snprintf(status->phase, sizeof(status->phase), "probe_pending");
    if (write_operation_status(0) < 0) {
        fail("persist rename capability probe intent");
    }
}

static void mark_operation_probe_complete(void) {
    struct operation_status *status = &current_operation_status;
    snprintf(status->phase, sizeof(status->phase), "probe_complete");
    if (write_operation_status(0) < 0) {
        fail("persist completed rename capability probe");
    }
}

static void mark_operation_mutation_started(void) {
    current_operation_status.mutation_started = 1;
}

static void complete_operation_status(const char *result_sha256,
                                      uint64_t result_length) {
    struct operation_status *status = &current_operation_status;
    status->complete = 1;
    snprintf(status->phase, sizeof(status->phase), "complete");
    snprintf(status->result_sha256, sizeof(status->result_sha256), "%s", result_sha256);
    status->result_length = result_length;
    snprintf(status->write_state, sizeof(status->write_state), "complete");
    snprintf(status->flush_state, sizeof(status->flush_state), "complete");
    if (write_operation_status(0) < 0) {
        fail("persist completed operation status");
    }
}

static void query_operation_status(const char *stage_root, const char *operation_id,
                                   const char *version) {
    if (!valid_operation_id(operation_id)) {
        errno = EINVAL;
        fail("invalid operation status query identity");
    }
    if (strcmp(version, "v1") != 0 && strcmp(version, "v2") != 0) {
        errno = EINVAL;
        fail("unsupported operation status query version");
    }
    int stage_fd = open_absolute_directory(stage_root);
    char name[160];
    char prefix[160];
    int name_length = snprintf(name, sizeof(name), ".operation-%s.%s", operation_id,
                               version);
    int prefix_length = snprintf(prefix, sizeof(prefix), "STATUS %c %s ",
                                 version[1], operation_id);
    if (name_length <= 0 || (size_t)name_length >= sizeof(name) ||
        prefix_length <= 0 || (size_t)prefix_length >= sizeof(prefix)) {
        close(stage_fd);
        errno = EOVERFLOW;
        fail("format operation status query");
    }
    int descriptor = openat(stage_fd, name, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (descriptor < 0) {
        int open_error = errno;
        close(stage_fd);
        if (open_error == ENOENT && strcmp(version, "v2") == 0) {
            static const char missing_status[] = "missing\n";
            if (write_all_status(STDOUT_FILENO, missing_status,
                                 sizeof(missing_status) - 1) < 0) {
                fail("write missing operation status response");
            }
            return;
        }
        errno = open_error;
        fail("open durable operation status");
    }
    struct stat status;
    if (fstat(descriptor, &status) < 0 || !S_ISREG(status.st_mode) ||
        status.st_size <= 0 || status.st_size > 2048) {
        close(descriptor);
        close(stage_fd);
        errno = EINVAL;
        fail("validate durable operation status");
    }
    char line[2049];
    size_t used = 0;
    while (used < (size_t)status.st_size) {
        ssize_t count = read(descriptor, line + used, (size_t)status.st_size - used);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            close(descriptor);
            close(stage_fd);
            fail("read durable operation status");
        }
        used += (size_t)count;
    }
    close(descriptor);
    close(stage_fd);
    if (used < (size_t)prefix_length || memcmp(line, prefix, (size_t)prefix_length) != 0 ||
        line[used - 1] != '\n') {
        errno = EINVAL;
        fail("operation status identity does not match query");
    }
    if (write_all_status(STDOUT_FILENO, line, used) < 0) {
        fail("write operation status response");
    }
}

static void create_file_exclusive(int root_fd, const char *stage_root,
                                  const char *relative, const char *expected,
                                  const char *expected_source_sha256,
                                  const char *operation_id) {
    struct path_parts path = split_relative(relative);
    if (path.count != 1 || strcmp(expected, "absent") != 0 ||
        !valid_operation_id(operation_id)) {
        errno = EINVAL;
        fail("create-only configuration arguments");
    }

    int stage_fd = open_absolute_directory(stage_root);
    int source_parent = open_relative_parent(stage_fd, &path);
    int source = openat(source_parent, path.items[0], O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (source < 0) {
        fail("open staged configuration without links");
    }
    struct stat source_status;
    if (fstat(source, &source_status) < 0 || !S_ISREG(source_status.st_mode)) {
        errno = EINVAL;
        fail("validate staged configuration file");
    }
    char source_digest[65];
    sha256_from_fd(source, source_digest);
    if (strcmp(source_digest, expected_source_sha256) != 0) {
        errno = ESTALE;
        fail_with_status(11, "staged configuration digest mismatch");
    }
    if (lseek(source, 0, SEEK_SET) < 0) {
        fail("rewind staged configuration");
    }

    begin_operation_status(stage_root, operation_id, "create", expected_source_sha256,
(uint64_t)source_status.st_size, "absent", 0, "retroarch.cfg", NULL);

    int destination_parent = open_relative_parent(root_fd, &path);
    struct stat existing_target;
    if (fstatat(destination_parent, path.items[0], &existing_target,
                 AT_SYMLINK_NOFOLLOW) == 0) {
        fprintf(stderr, "selected-root helper target already exists\n");
        exit(10);
    }
    if (errno != ENOENT) {
        fail("inspect final configuration target");
    }
    await_operation_commit(operation_id);
    mark_operation_commit_pending();
    test_final_open_race(destination_parent, path.items[0]);
    if (fstatat(destination_parent, path.items[0], &existing_target,
                 AT_SYMLINK_NOFOLLOW) == 0) {
        fprintf(stderr, "selected-root helper target already exists\n");
        exit(10);
    }
    if (errno != ENOENT) {
        fail("recheck final configuration target after COMMIT");
    }
    int destination = openat(destination_parent, path.items[0],
                             O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                             0644);
    if (destination < 0) {
        if (errno == EEXIST) {
            fprintf(stderr, "selected-root helper target already exists\n");
            exit(10);
        }
        fail("create configuration with exclusive final-path open");
    }
    mark_operation_mutation_started();
    test_partial_final_write(destination);

    /*
     * From this point onward, failure may leave partial bytes at the final
     * path. Never unlink or replace that path; report the outcome as
     * unverified so a later review must inspect it explicitly.
     */
    char buffer[65536];
    for (;;) {
        ssize_t read_count = read(source, buffer, sizeof(buffer));
        if (read_count == 0) {
            break;
        }
        if (read_count < 0) {
            if (errno == EINTR) {
                continue;
            }
            fail_with_status(12, "read staged configuration");
        }
        ssize_t offset = 0;
        while (offset < read_count) {
            ssize_t write_count = write(destination, buffer + offset,
                                        (size_t)(read_count - offset));
            if (write_count < 0 && errno == EINTR) {
                continue;
            }
            if (write_count <= 0) {
                fail_with_status(12, "write final configuration");
            }
            offset += write_count;
        }
    }
    if (fchmod(destination, 0644) < 0 || fsync(destination) < 0) {
        fail_with_status(12, "flush final configuration");
    }
    if (close(destination) < 0) {
        fail_with_status(12, "close final configuration");
    }

    int directory_fd = openat(destination_parent, ".",
                              O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (directory_fd < 0 || fsync(directory_fd) < 0) {
        fail_with_status(12, "flush configuration parent directory");
    }
    close(directory_fd);

    int readback = open_final_configuration_readback(
        destination_parent, path.items[0],
        O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
    if (readback < 0) {
        fail_with_status(12, "reopen final configuration without links");
    }
    struct stat readback_status;
    if (fstat(readback, &readback_status) < 0 ||
        !S_ISREG(readback_status.st_mode) ||
        readback_status.st_size != source_status.st_size) {
        errno = EIO;
        fail_with_status(12, "validate final configuration length");
    }
    char readback_digest[65];
    sha256_from_fd(readback, readback_digest);
    if (strcmp(readback_digest, expected_source_sha256) != 0) {
        errno = ESTALE;
        fail_with_status(12, "verify final configuration digest");
    }

    complete_operation_status(readback_digest, (uint64_t)readback_status.st_size);

    printf("CREATED %" PRIdMAX " %s write=complete flush=complete\n",
           (intmax_t)readback_status.st_size, readback_digest);
    close(readback);
    close(destination_parent);
    close(source);
    close(source_parent);
    close(stage_fd);
}

static void publish_file(int root_fd, const char *stage_root, const char *relative,
                         const char *expected, const char *expected_source_sha256) {
    struct path_parts path = split_relative(relative);
    int stage_fd = open_absolute_directory(stage_root);
    int source_parent = open_relative_parent(stage_fd, &path);
    int source = openat(source_parent, path.items[path.count - 1],
                        O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (source < 0) {
        fail("open staged file without following links");
    }
    struct stat source_status;
    if (fstat(source, &source_status) < 0 || !S_ISREG(source_status.st_mode)) {
        errno = EINVAL;
        fail("validate staged regular file");
    }
    char source_digest[65];
    if (lseek(source, 0, SEEK_SET) < 0) {
        fail("rewind staged file for digest validation");
    }
    sha256_from_fd(source, source_digest);
    if (strcmp(source_digest, expected_source_sha256) != 0) {
        errno = ESTALE;
        fail("staged file digest mismatch");
    }
    if (lseek(source, 0, SEEK_SET) < 0) {
        fail("rewind staged file for publication");
    }

    int destination_parent = open_relative_parent(root_fd, &path);
    char temporary[80];
    int destination = -1;
    for (unsigned int attempt = 0; attempt < 32; attempt++) {
        snprintf(temporary, sizeof(temporary), ".emuchef-copy-%ld-%u", (long)getpid(), attempt);
        destination = openat(destination_parent, temporary,
            O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                             source_status.st_mode & 0777);
        if (destination >= 0 || errno != EEXIST) {
            break;
        }
    }
    if (destination < 0) {
        fail("create selected-root temporary file");
    }

    char buffer[65536];
    for (;;) {
        ssize_t read_count = read(source, buffer, sizeof(buffer));
        if (read_count == 0) {
            break;
        }
        if (read_count < 0) {
            if (errno == EINTR) {
                continue;
            }
            fail("read staged file");
        }
        ssize_t offset = 0;
        while (offset < read_count) {
            ssize_t write_count = write(destination, buffer + offset,
                                        (size_t)(read_count - offset));
            if (write_count < 0 && errno == EINTR) {
                continue;
            }
            if (write_count <= 0) {
                fail("write selected-root temporary file");
            }
            offset += write_count;
        }
    }
    if (fchmod(destination, source_status.st_mode & 0777) < 0 || fsync(destination) < 0) {
        fail("flush selected-root temporary file");
    }
    char published_digest[65];
    if (lseek(destination, 0, SEEK_SET) < 0) {
        fail("rewind selected-root temporary file for digest validation");
    }
    sha256_from_fd(destination, published_digest);
    if (strcmp(published_digest, expected_source_sha256) != 0) {
        unlinkat(destination_parent, temporary, 0);
        errno = ESTALE;
        fail("staged file digest mismatch");
    }
    close(destination);
    verify_entry_precondition(destination_parent, path.items[path.count - 1], expected);
    if (renameat(destination_parent, temporary, destination_parent,
                 path.items[path.count - 1]) < 0) {
        unlinkat(destination_parent, temporary, 0);
        fail("publish selected-root file");
    }
    sync_directory(destination_parent, "flush selected-root directory after publish");

    close(source);
    close(source_parent);
    close(stage_fd);
    close(destination_parent);
    free(path.items);
    free(path.storage);
}

static void write_fd_all(int descriptor, const unsigned char *bytes, size_t length) {
    size_t offset = 0;
    while (offset < length) {
        ssize_t count = write(descriptor, bytes + offset, length - offset);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            fail("write configuration readback");
        }
        offset += (size_t)count;
    }
}

static void publish_stream(int root_fd, const char *selected_identity,
                           const char *stage_root,
                           const char *recovery_relative,
                           const char *recovery_owner_id,
                           const char *relative, const char *expected,
                           const char *expected_source_sha256,
                           const char *operation_id, uint64_t source_length) {
    struct path_parts path = split_relative(relative);
    bool invalid_path = false;
    for (const unsigned char *cursor = (const unsigned char *)relative;
         *cursor != '\0'; cursor++) {
        if (*cursor < 0x20 || *cursor == 0x7f) {
            invalid_path = true;
            break;
        }
    }
    if (path.count == 0 || strlen(relative) >= 256 || invalid_path ||
        strlen(expected_source_sha256) != 64 || !valid_operation_id(operation_id) ||
        !valid_operation_id(recovery_owner_id) ||
        (strcmp(expected, "absent") != 0 && strncmp(expected, "file|", 5) != 0)) {
        errno = EINVAL;
        fail("invalid reviewed ROM publication request");
    }
#ifdef __ANDROID__
    if (getuid() != 2000 || geteuid() != 2000) {
        errno = EPERM;
        fail("ROM helper requires ordinary Android shell identity");
    }
#endif

    const char *leaf = path.items[path.count - 1];
    int reviewed_parent = open_relative_parent_optional(root_fd, &path);
    bool parent_was_present = reviewed_parent >= 0;
    if (!parent_was_present && errno != ENOENT) {
        free(path.items);
        free(path.storage);
        fail("inspect reviewed ROM destination parent");
    }
    if (!parent_was_present && strcmp(expected, "absent") != 0) {
        free(path.items);
        free(path.storage);
        stale_entry();
    }

    char original_sha256[65] = "absent";
    uint64_t original_length = 0;
    int reviewed_destination = -1;
    struct stat original_status;
    memset(&original_status, 0, sizeof(original_status));
    struct stat reviewed_parent_status;
    memset(&reviewed_parent_status, 0, sizeof(reviewed_parent_status));
    if (parent_was_present) {
        verify_entry_precondition(reviewed_parent, leaf, expected);
        if (strncmp(expected, "file|", 5) == 0) {
            const char *digest = strrchr(expected, '|');
            if (digest == NULL || strlen(digest + 1) != 64) {
                close(reviewed_parent);
                free(path.items);
                free(path.storage);
                errno = EINVAL;
                fail("invalid reviewed ROM destination digest");
            }
            memcpy(original_sha256, digest + 1, sizeof(original_sha256));
            reviewed_destination = openat(reviewed_parent, leaf,
                                          O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
            if (reviewed_destination < 0 ||
                fstat(reviewed_destination, &original_status) < 0 ||
                !S_ISREG(original_status.st_mode) || original_status.st_size < 0) {
                if (reviewed_destination >= 0) {
                    close(reviewed_destination);
                }
                close(reviewed_parent);
                free(path.items);
                free(path.storage);
                fail("inspect reviewed ROM destination length");
            }
            original_length = (uint64_t)original_status.st_size;
        }
        if (fstat(reviewed_parent, &reviewed_parent_status) < 0) {
            close(reviewed_parent);
            free(path.items);
            free(path.storage);
            fail("retain reviewed ROM destination parent");
        }
    }

    await_operation_commit(operation_id);
    begin_operation_status(stage_root, operation_id, "publish",
                           expected_source_sha256, source_length,
                           original_sha256, original_length, relative,
                           recovery_relative);
    mark_operation_commit_pending();
    mark_operation_mutation_started();

    int recovery_fd = open_recovery_directory(root_fd, recovery_relative,
                                              recovery_owner_id,
                                              selected_identity);
    int destination_parent = open_relative_parent_create(root_fd, &path);
    if (parent_was_present) {
        struct stat current_parent_status;
        if (fstat(destination_parent, &current_parent_status) < 0 ||
            current_parent_status.st_dev != reviewed_parent_status.st_dev ||
            current_parent_status.st_ino != reviewed_parent_status.st_ino) {
            close(destination_parent);
            close(recovery_fd);
            close(reviewed_parent);
            free(path.items);
            free(path.storage);
            stale_entry();
        }
        close(reviewed_parent);
    }
    verify_entry_precondition(destination_parent, leaf, expected);
    int exchange_supported = ensure_rename_capabilities(
        destination_parent, recovery_fd, operation_id);
    if (strcmp(current_operation_status.phase, "probe_complete") == 0) {
        snprintf(current_operation_status.phase,
                 sizeof(current_operation_status.phase), "commit_pending");
    }
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    if (getenv("EMU_CHEF_TEST_DISABLE_RENAME_EXCHANGE") != NULL) {
        exchange_supported = 0;
    }
#endif
    current_operation_status.exchange_supported = exchange_supported;
    if (write_operation_status(0) < 0) {
        fail("persist ROM rename capability evidence");
    }

#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    const char *destination_race =
        getenv("EMU_CHEF_TEST_PUBLISH_STREAM_DESTINATION_RACE");
    if (destination_race != NULL) {
        char raced_name[96];
        int raced_name_length = snprintf(raced_name, sizeof(raced_name),
                                         ".emuchef-test-race-%ld",
                                         (long)getpid());
        if (raced_name_length <= 0 ||
            (size_t)raced_name_length >= sizeof(raced_name)) {
            errno = EOVERFLOW;
            fail("format test ROM destination replacement");
        }
        int raced_file = openat(destination_parent, raced_name,
                                O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW |
                                    O_CLOEXEC,
                                0600);
        if (raced_file < 0) {
            fail("create test ROM destination replacement");
        }
        static const unsigned char raced_payload[] = "concurrent ROM bytes";
        write_fd_all(raced_file, raced_payload, sizeof(raced_payload) - 1);
        if (fsync(raced_file) < 0 || close(raced_file) < 0) {
            fail("flush test ROM destination replacement");
        }
        if (renameat(destination_parent, raced_name, destination_parent, leaf) < 0) {
            fail("replace test ROM destination");
        }
    }
#endif

    struct stat unexpected_status;
    if (fstatat(recovery_fd, current_operation_status.stage_name,
                &unexpected_status, AT_SYMLINK_NOFOLLOW) == 0 ||
        fstatat(recovery_fd, current_operation_status.original_name,
                &unexpected_status, AT_SYMLINK_NOFOLLOW) == 0) {
        errno = EEXIST;
        fail("operation recovery entry already exists");
    }
    if (errno != ENOENT) {
        fail("inspect operation recovery entries");
    }

    int destination = openat(recovery_fd, current_operation_status.stage_name,
                             O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                             0600);
    if (destination < 0) {
        fail("create operation-owned ROM staging file");
    }
    uint64_t received = 0;
    unsigned char buffer[65536];
    while (received < source_length) {
        size_t requested = sizeof(buffer);
        if (source_length - received < requested) {
            requested = (size_t)(source_length - received);
        }
        ssize_t count = read(STDIN_FILENO, buffer, requested);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            close(destination);
            errno = EIO;
            fail("receive complete reviewed ROM payload");
        }
        write_fd_all(destination, buffer, (size_t)count);
        received += (uint64_t)count;
    }
    unsigned char extra;
    ssize_t extra_count;
    do {
        extra_count = read(STDIN_FILENO, &extra, sizeof(extra));
    } while (extra_count < 0 && errno == EINTR);
    if (extra_count != 0 || fchmod(destination, 0644) < 0 ||
        fsync(destination) < 0 || lseek(destination, 0, SEEK_SET) < 0) {
        close(destination);
        errno = EIO;
        fail("validate and flush staged ROM payload");
    }

    char staged_digest[65];
    struct stat staged_status;
    sha256_from_fd(destination, staged_digest);
    if (strcmp(staged_digest, expected_source_sha256) != 0 ||
        fstat(destination, &staged_status) < 0 || !S_ISREG(staged_status.st_mode) ||
        staged_status.st_size < 0 ||
        (uint64_t)staged_status.st_size != source_length) {
        close(destination);
        errno = ESTALE;
        fail("staged ROM payload digest or length changed");
    }
    sync_directory(recovery_fd, "flush staged ROM entry");
    current_operation_status.staged_device = (uint64_t)staged_status.st_dev;
    current_operation_status.staged_inode = (uint64_t)staged_status.st_ino;
    current_operation_status.original_device = (uint64_t)original_status.st_dev;
    current_operation_status.original_inode = (uint64_t)original_status.st_ino;
    snprintf(current_operation_status.phase,
             sizeof(current_operation_status.phase), "prepared");
    snprintf(current_operation_status.write_state,
             sizeof(current_operation_status.write_state), "complete");
    snprintf(current_operation_status.flush_state,
             sizeof(current_operation_status.flush_state), "complete");
    if (write_operation_status(0) < 0) {
        fail("persist ROM replacement intent");
    }
    verify_entry_precondition(destination_parent, leaf, expected);

#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    const char *absent_target_race =
        getenv("EMU_CHEF_TEST_PUBLISH_STREAM_ABSENT_TARGET_RACE");
    if (strcmp(expected, "absent") == 0 && absent_target_race != NULL) {
        static const unsigned char raced_payload[] = "concurrent ROM bytes";
        int raced = openat(destination_parent, leaf,
                           O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                           0644);
        if (raced < 0) {
            fail("create test ROM target after precondition");
        }
        write_fd_all(raced, raced_payload, sizeof(raced_payload) - 1);
        if (fsync(raced) < 0 || close(raced) < 0) {
            fail("flush test ROM target after precondition");
        }
    }
    const char *rollback_race =
        getenv("EMU_CHEF_TEST_PUBLISH_STREAM_ROLLBACK_RACE");
    if (rollback_race != NULL && strcmp(rollback_race, "after-park") != 0) {
        static const unsigned char changed_payload[] =
            "concurrent bytes before rollback";
        if (strcmp(rollback_race, "identity-replacement") == 0) {
            static const unsigned char identity_replacement_payload[] =
                "concurrent ROM bytes";
            const char *raced_name = ".test-raced-destination";
            int changed = openat(destination_parent, raced_name,
                                 O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW |
                                     O_CLOEXEC,
                                 0644);
            if (changed < 0) {
                fail("create test ROM destination replacement");
            }
            write_fd_all(changed, identity_replacement_payload,
                         sizeof(identity_replacement_payload) - 1);
            if (fsync(changed) < 0 || close(changed) < 0 ||
                renameat(destination_parent, raced_name, destination_parent,
                         leaf) < 0) {
                fail("publish test ROM destination replacement");
            }
            sync_directory(destination_parent,
                           "flush test ROM destination replacement");
        } else {
            int changed = openat(destination_parent, leaf,
                                 O_WRONLY | O_TRUNC | O_NOFOLLOW | O_CLOEXEC);
            if (changed < 0) {
                fail("open test ROM destination before rollback");
            }
            write_fd_all(changed, changed_payload, sizeof(changed_payload) - 1);
            if (fsync(changed) < 0 || close(changed) < 0) {
                fail("flush test ROM destination before rollback");
            }
        }
    }
#endif

    int publish_result = -1;
    if (strcmp(expected, "absent") == 0) {
        publish_result = rename_without_replacement_between(
            recovery_fd, current_operation_status.stage_name,
            destination_parent, leaf);
        if (publish_result < 0) {
            fail("publish reviewed absent ROM payload");
        }
        sync_directory(destination_parent, "flush published ROM destination");
        sync_directory(recovery_fd, "flush published ROM recovery directory");
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
        if (getenv("EMU_CHEF_TEST_EXIT_AFTER_PUBLISH_RENAME") != NULL) {
            _exit(91);
        }
#endif
    } else if (exchange_supported) {
        publish_result = exchange_entries_between(
            recovery_fd, current_operation_status.stage_name,
            destination_parent, leaf);
        if (publish_result < 0) {
            fail("exchange reviewed ROM payload");
        }
        sync_directory(destination_parent, "flush exchanged ROM destination");
        sync_directory(recovery_fd, "flush exchanged ROM recovery directory");
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
        if (getenv("EMU_CHEF_TEST_EXIT_AFTER_PUBLISH_RENAME") != NULL) {
            _exit(92);
        }
        const char *during_rollback =
            getenv("EMU_CHEF_TEST_PUBLISH_STREAM_ROLLBACK_RACE");
        if (during_rollback != NULL &&
            strcmp(during_rollback, "during") == 0) {
            char raced_name[96];
            int raced_name_length = snprintf(raced_name, sizeof(raced_name),
                                             ".emuchef-test-during-%ld",
                                             (long)getpid());
            if (raced_name_length <= 0 ||
                (size_t)raced_name_length >= sizeof(raced_name)) {
                errno = EOVERFLOW;
                fail("format test ROM rollback replacement");
            }
            int raced_file = openat(destination_parent, raced_name,
                                    O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW |
                                        O_CLOEXEC,
                                    0600);
            if (raced_file < 0) {
                fail("create test ROM rollback replacement");
            }
            static const unsigned char raced_payload[] =
                "concurrent bytes during rollback";
            write_fd_all(raced_file, raced_payload, sizeof(raced_payload) - 1);
            if (fsync(raced_file) < 0 || close(raced_file) < 0 ||
                exchange_entries(destination_parent, raced_name, leaf) < 0) {
                fail("replace test ROM destination during rollback");
            }
            char raced_candidate[160];
            int candidate_length = snprintf(raced_candidate,
                                            sizeof(raced_candidate),
                                            ".candidate-%s", operation_id);
            if (candidate_length <= 0 ||
                (size_t)candidate_length >= sizeof(raced_candidate) ||
                rename_without_replacement_between(
                    destination_parent, raced_name, recovery_fd,
                    raced_candidate) < 0) {
                fail("retain test ROM candidate during rollback");
            }
            sync_directory(destination_parent,
                           "flush test ROM destination after rollback race");
            sync_directory(recovery_fd,
                           "flush test ROM recovery after rollback race");
        }
#endif
        if (!entry_matches_open_file(destination_parent, leaf, destination)) {
            errno = ESTALE;
            fail("published ROM destination changed during replacement");
        }
        int parked = rename_without_replacement_between(
            recovery_fd, current_operation_status.stage_name,
            recovery_fd, current_operation_status.original_name);
        if (parked < 0) {
            fail("park exchanged ROM original without replacement");
        }
        if (reviewed_destination < 0 ||
            !entry_matches_open_file(recovery_fd,
                                     current_operation_status.original_name,
                                     reviewed_destination) ||
            !open_file_matches_digest(reviewed_destination, original_sha256)) {
            /* Restore the exact entry displaced by this exchange, then return
             * this invocation's candidate to staging. No earlier file is
             * rolled back, and every reverse move is identity-checked. */
            int displaced = openat(recovery_fd,
                                   current_operation_status.original_name,
                                   O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
            struct stat displaced_status;
            if (displaced < 0 || fstat(displaced, &displaced_status) < 0 ||
                !S_ISREG(displaced_status.st_mode) ||
                !entry_matches_open_file(recovery_fd,
                                         current_operation_status.original_name,
                                         displaced) ||
                !entry_matches_open_file(destination_parent, leaf, destination)) {
                if (displaced >= 0) {
                    close(displaced);
                }
                errno = ESTALE;
                fail("verify exchanged ROM entries before compensation");
            }
            if (exchange_entries_between(
                    recovery_fd, current_operation_status.original_name,
                    destination_parent, leaf) < 0) {
                close(displaced);
                fail("restore displaced ROM destination");
            }
            if (!entry_matches_open_file(destination_parent, leaf, displaced) ||
                !entry_matches_open_file(recovery_fd,
                                         current_operation_status.original_name,
                                         destination)) {
                close(displaced);
                fail("verify restored ROM destination");
            }
            sync_directory(destination_parent,
                           "flush restored ROM destination");
            sync_directory(recovery_fd,
                           "flush restored ROM recovery directory");
            if (rename_without_replacement_between(
                    recovery_fd, current_operation_status.original_name,
                    recovery_fd, current_operation_status.stage_name) < 0 ||
                !entry_matches_open_file(recovery_fd,
                                         current_operation_status.stage_name,
                                         destination)) {
                close(displaced);
                fail("return staged ROM candidate after compensation");
            }
            sync_directory(recovery_fd,
                           "flush staged ROM candidate after compensation");
            if (close(displaced) < 0) {
                fail("close displaced ROM entry after compensation");
            }
            snprintf(current_operation_status.phase,
                     sizeof(current_operation_status.phase), "aborted");
            if (write_operation_status(0) < 0) {
                fail("persist compensated ROM replacement");
            }
            errno = ESTALE;
            fail("reviewed ROM original changed during exchange");
        }
        sync_directory(recovery_fd, "flush parked ROM original");
    } else {
        if (rename_without_replacement_between(
                destination_parent, leaf, recovery_fd,
                current_operation_status.original_name) < 0) {
            fail("park reviewed ROM original without replacement");
        }
        sync_directory(destination_parent, "flush parked ROM destination");
        sync_directory(recovery_fd, "flush parked ROM recovery directory");
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
        if (getenv("EMU_CHEF_TEST_EXIT_AFTER_ORIGINAL_PARK") != NULL) {
            _exit(93);
        }
#endif
        if (reviewed_destination < 0 ||
            !entry_matches_open_file(recovery_fd,
                                     current_operation_status.original_name,
                                     reviewed_destination) ||
            !open_file_matches_digest(reviewed_destination, original_sha256)) {
            struct stat absent;
            if (fstatat(destination_parent, leaf, &absent, AT_SYMLINK_NOFOLLOW) < 0 &&
                errno == ENOENT) {
                (void)rename_without_replacement_between(
                    recovery_fd, current_operation_status.original_name,
                    destination_parent, leaf);
                sync_directory(destination_parent,
                               "flush restored ROM destination after mismatch");
                sync_directory(recovery_fd,
                               "flush restored ROM original after mismatch");
            }
            errno = ESTALE;
            fail("parked ROM original differs from reviewed identity");
        }
        snprintf(current_operation_status.phase,
                 sizeof(current_operation_status.phase), "original_parked");
        if (write_operation_status(0) < 0) {
            fail("persist parked ROM original identity");
        }
#ifdef EMUCHEF_COPY_COMMIT_HELPER_TEST
    if (rollback_race != NULL && strcmp(rollback_race, "after-park") == 0) {
        static const unsigned char occupied_payload[] =
            "unexpected destination after original park";
        int occupied = openat(destination_parent, leaf,
                              O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW |
                                  O_CLOEXEC,
                              0644);
        if (occupied < 0) {
            fail("create test ROM destination after original park");
        }
        write_fd_all(occupied, occupied_payload, sizeof(occupied_payload) - 1);
        if (fsync(occupied) < 0 || close(occupied) < 0) {
            fail("flush test ROM destination after original park");
        }
    }
#endif
        publish_result = rename_without_replacement_between(
            recovery_fd, current_operation_status.stage_name,
            destination_parent, leaf);
        if (publish_result < 0) {
            int saved_errno = errno;
            struct stat absent;
            if (fstatat(destination_parent, leaf, &absent, AT_SYMLINK_NOFOLLOW) < 0 &&
                errno == ENOENT &&
                entry_matches_open_file(recovery_fd,
                                        current_operation_status.original_name,
                                        reviewed_destination)) {
                if (rename_without_replacement_between(
                        recovery_fd, current_operation_status.original_name,
                        destination_parent, leaf) == 0) {
                    sync_directory(destination_parent,
                                   "flush restored ROM destination after publish refusal");
                    sync_directory(recovery_fd,
                                   "flush restored ROM original after publish refusal");
                    snprintf(current_operation_status.phase,
                             sizeof(current_operation_status.phase), "aborted");
                    (void)write_operation_status(0);
                }
            }
            errno = saved_errno;
            fail("publish replacement ROM without overwriting an entry");
        }
        sync_directory(destination_parent, "flush replacement ROM destination");
        sync_directory(recovery_fd, "flush replacement ROM recovery directory");
    }

    snprintf(current_operation_status.phase,
             sizeof(current_operation_status.phase), "published");
    if (write_operation_status(0) < 0) {
        fail("persist published ROM identity");
    }

    char readback_digest[65];
    struct stat readback_status;
    int readback = openat(destination_parent, leaf,
                          O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (readback < 0 || fstat(readback, &readback_status) < 0 ||
        !S_ISREG(readback_status.st_mode) || readback_status.st_size < 0 ||
        (uint64_t)readback_status.st_size != source_length ||
        !entry_matches_open_file(destination_parent, leaf, destination)) {
        if (readback >= 0) {
            close(readback);
        }
        fail("inspect published ROM readback");
    }
    sha256_from_fd(readback, readback_digest);
    if (strcmp(readback_digest, expected_source_sha256) != 0) {
        close(readback);
        errno = ESTALE;
        fail("published ROM readback digest changed");
    }
    complete_operation_status(readback_digest, source_length);
    printf("APPLIED %s %" PRIu64 "\n", readback_digest, source_length);
    if (fflush(stdout) != 0) {
        fail("flush ROM terminal result");
    }
    close(readback);
    close(destination);
    if (reviewed_destination >= 0) {
        close(reviewed_destination);
    }
    close(destination_parent);
    close(recovery_fd);
    free(path.items);
    free(path.storage);
}
static void read_configuration_base64(int root_fd, const char *relative_path,
                                      const char *precondition) {
    static const char alphabet[] =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const size_t maximum_length = MAX_CONFIGURATION_BYTES;
    if (strcmp(precondition, "regular") != 0) {
        fail("invalid configuration read precondition");
    }

    struct path_parts path = split_relative(relative_path);
    if (path.count != 1 || strcmp(path.items[0], "retroarch.cfg") != 0) {
        fail("configuration read requires the reviewed RetroArch config basename");
    }
    int parent_fd = open_relative_parent(root_fd, &path);
    if (parent_fd < 0) {
        fail("open RetroArch configuration parent");
    }

    struct stat entry_status;
    if (fstatat(parent_fd, path.items[0], &entry_status, AT_SYMLINK_NOFOLLOW) < 0 ||
        !S_ISREG(entry_status.st_mode) || entry_status.st_size < 0 ||
        (uint64_t)entry_status.st_size > maximum_length) {
        close(parent_fd);
        fail("RetroArch configuration is not a bounded regular file");
    }
    int configuration_fd = openat(parent_fd, path.items[0],
                                  O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (configuration_fd < 0) {
        close(parent_fd);
        fail("open RetroArch configuration without following symlinks");
    }
    struct stat opened_status;
    if (fstat(configuration_fd, &opened_status) < 0 || !S_ISREG(opened_status.st_mode) ||
        opened_status.st_dev != entry_status.st_dev ||
        opened_status.st_ino != entry_status.st_ino || opened_status.st_size < 0 ||
        (uint64_t)opened_status.st_size > maximum_length) {
        close(configuration_fd);
        close(parent_fd);
        fail("RetroArch configuration changed while it was opened");
    }

    size_t length = (size_t)opened_status.st_size;
    unsigned char *contents = malloc(length == 0 ? 1 : length);
    if (contents == NULL) {
        close(configuration_fd);
        close(parent_fd);
        fail("allocate RetroArch configuration readback");
    }
    size_t offset = 0;
    while (offset < length) {
        ssize_t count = read(configuration_fd, contents + offset, length - offset);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            free(contents);
            close(configuration_fd);
            close(parent_fd);
            fail("read RetroArch configuration");
        }
        offset += (size_t)count;
    }

    struct stat final_status;
    char digest[65];
    if (fstat(configuration_fd, &final_status) < 0 ||
        final_status.st_dev != opened_status.st_dev ||
        final_status.st_ino != opened_status.st_ino || final_status.st_size != opened_status.st_size ||
        fstatat(parent_fd, path.items[0], &entry_status, AT_SYMLINK_NOFOLLOW) < 0 ||
        entry_status.st_dev != opened_status.st_dev || entry_status.st_ino != opened_status.st_ino) {
        free(contents);
        close(configuration_fd);
        close(parent_fd);
        fail("RetroArch configuration changed during readback");
    }
    if (lseek(configuration_fd, 0, SEEK_SET) < 0) {
        free(contents);
        close(configuration_fd);
        close(parent_fd);
        fail("rewind RetroArch configuration before digest verification");
    }
    sha256_from_fd(configuration_fd, digest);

    char header[96];
    int header_length = snprintf(header, sizeof(header), "READ %zu %s\n", length, digest);
    if (header_length <= 0 || (size_t)header_length >= sizeof(header)) {
        free(contents);
        close(configuration_fd);
        close(parent_fd);
        fail("format RetroArch configuration readback");
    }
    write_fd_all(STDOUT_FILENO, (const unsigned char *)header, (size_t)header_length);
    for (size_t index = 0; index < length; index += 3) {
        unsigned int value = (unsigned int)contents[index] << 16;
        if (index + 1 < length) {
            value |= (unsigned int)contents[index + 1] << 8;
        }
        if (index + 2 < length) {
            value |= (unsigned int)contents[index + 2];
        }
        unsigned char encoded[4] = {
            (unsigned char)alphabet[(value >> 18) & 0x3f],
            (unsigned char)alphabet[(value >> 12) & 0x3f],
            (unsigned char)(index + 1 < length ? alphabet[(value >> 6) & 0x3f] : '='),
            (unsigned char)(index + 2 < length ? alphabet[value & 0x3f] : '='),
        };
        write_fd_all(STDOUT_FILENO, encoded, sizeof(encoded));
    }
    write_fd_all(STDOUT_FILENO, (const unsigned char *)"\n", 1);
    free(contents);
    close(configuration_fd);
    close(parent_fd);
}

/* Keep canonical path and selected identity in separate argv entries. */
static int valid_operation_id(const char *operation_id) {
    static const char allowed[] =
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
    size_t length = strlen(operation_id);
    return length > 0 && length <= 128 &&
           strspn(operation_id, allowed) == length;
}

static void await_operation_commit(const char *operation_id) {
    if (!valid_operation_id(operation_id)) {
        fail("invalid operation identity for READY/COMMIT");
    }
    char expected[160];
    char received[160];
    int length = snprintf(expected, sizeof(expected), "COMMIT %s\n", operation_id);
    if (length < 0 || (size_t)length >= sizeof(expected)) {
        fail("format operation commit frame");
    }
    printf("READY %s\n", operation_id);
    if (fflush(stdout) != 0) {
        fail("flush operation READY frame");
    }
    /* Keep buffered stdio from consuming payload bytes after the commit frame. */
    for (int offset = 0; offset < length;) {
        ssize_t count = read(STDIN_FILENO, &received[offset], 1);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count != 1) {
            fail("operation COMMIT frame did not match READY identity");
        }
        offset++;
    }
    if (memcmp(received, expected, (size_t)length) != 0) {
        fail("operation COMMIT frame did not match READY identity");
    }
}

static void publish_directory(int root_fd, const char *relative,
                              const char *expected,
                              const char *operation_id) {
    await_operation_commit(operation_id);
    publish_directory_with_missing_parents(root_fd, relative, expected);
    printf("DIRECTORY_CREATED %s\n", operation_id);
    if (fflush(stdout) != 0) {
        fail("flush selected-root directory acknowledgement");
    }
}

static unsigned char *read_verified_staged_configuration(
    const char *stage_root, const char *expected_source_sha256,
    size_t *source_length) {
    int stage_fd = open(stage_root, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (stage_fd < 0) {
        fail("open staged configuration directory");
    }
    int source_fd = openat(stage_fd, "retroarch.cfg",
                           O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (source_fd < 0) {
        close(stage_fd);
        fail("open staged RetroArch configuration");
    }
    struct stat source_status;
    if (fstat(source_fd, &source_status) < 0 || !S_ISREG(source_status.st_mode) ||
        source_status.st_size < 0 ||
        (uint64_t)source_status.st_size > MAX_CONFIGURATION_BYTES) {
        close(source_fd);
        close(stage_fd);
        fail("staged RetroArch configuration is not a bounded regular file");
    }

    *source_length = (size_t)source_status.st_size;
    unsigned char *contents = malloc(*source_length == 0 ? 1 : *source_length);
    if (contents == NULL) {
        close(source_fd);
        close(stage_fd);
        fail("allocate staged RetroArch configuration");
    }
    size_t offset = 0;
    while (offset < *source_length) {
        ssize_t count = read(source_fd, contents + offset, *source_length - offset);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            free(contents);
            close(source_fd);
            close(stage_fd);
            fail("read staged RetroArch configuration");
        }
        offset += (size_t)count;
    }

    char actual_source_sha256[65];
    if (lseek(source_fd, 0, SEEK_SET) < 0) {
        free(contents);
        close(source_fd);
        close(stage_fd);
        fail("rewind staged RetroArch configuration");
    }
    sha256_from_fd(source_fd, actual_source_sha256);
    if (strcmp(actual_source_sha256, expected_source_sha256) != 0) {
        free(contents);
        close(source_fd);
        close(stage_fd);
        fail("staged RetroArch configuration digest changed");
    }
    close(source_fd);
    close(stage_fd);
    return contents;
}

static void replace_configuration_in_place(
    int root_fd, const char *stage_root, const char *relative_path,
    const char *expected_original_sha256, const char *expected_original_length,
    const char *expected_source_sha256, const char *operation_id) {
    char *length_end = NULL;
    errno = 0;
    unsigned long long parsed_original_length =
        strtoull(expected_original_length, &length_end, 10);
    if (errno != 0 || length_end == expected_original_length || *length_end != '\0' ||
        parsed_original_length > MAX_CONFIGURATION_BYTES ||
        strlen(expected_original_sha256) != 64 ||
        strlen(expected_source_sha256) != 64) {
        fail("invalid RetroArch configuration replacement precondition");
    }

    struct path_parts path = split_relative(relative_path);
    if (path.count == 0) {
        free(path.storage);
        fail("invalid RetroArch configuration replacement path");
    }
    const char *entry_name = path.items[path.count - 1];
    int parent_fd = open_relative_parent(root_fd, &path);
    if (parent_fd < 0) {
        free(path.storage);
        fail("open RetroArch configuration parent for replacement");
    }

    size_t source_length = 0;
    /* Bind target refusals to the reviewed operation before emitting READY. */
    unsigned char *source_contents = read_verified_staged_configuration(
        stage_root, expected_source_sha256, &source_length);
    begin_operation_status(stage_root, operation_id, "replace",
                           expected_source_sha256, (uint64_t)source_length,
                           expected_original_sha256, (uint64_t)parsed_original_length,
                           "retroarch.cfg", NULL);
    int target_fd = -1;
    struct stat target_status;
    struct stat named_status;
    char actual_original_sha256[65];
    char actual_destination_sha256[65];

    if (fstatat(parent_fd, entry_name, &named_status, AT_SYMLINK_NOFOLLOW) < 0 ||
        !S_ISREG(named_status.st_mode)) {
        free(source_contents);
        close(parent_fd);
        free(path.storage);
        fail("RetroArch configuration replacement target is not a regular file");
    }
    target_fd = openat(parent_fd, entry_name, O_RDWR | O_NOFOLLOW | O_CLOEXEC);
    if (target_fd < 0 || fstat(target_fd, &target_status) < 0 ||
        !S_ISREG(target_status.st_mode) || target_status.st_dev != named_status.st_dev ||
        target_status.st_ino != named_status.st_ino || target_status.st_size < 0 ||
        (unsigned long long)target_status.st_size != parsed_original_length) {
        if (target_fd >= 0) {
            close(target_fd);
        }
        free(source_contents);
        close(parent_fd);
        free(path.storage);
        fail("RetroArch configuration replacement target changed");
    }
    sha256_from_fd(target_fd, actual_original_sha256);
    if (strcmp(actual_original_sha256, expected_original_sha256) != 0 ||
        lseek(target_fd, 0, SEEK_SET) < 0) {
        free(source_contents);
        close(target_fd);
        close(parent_fd);
        free(path.storage);
        fail("RetroArch configuration original-file precondition failed");
    }

    await_operation_commit(operation_id);
    mark_operation_commit_pending();

    if (fstatat(parent_fd, entry_name, &named_status, AT_SYMLINK_NOFOLLOW) < 0 ||
        !S_ISREG(named_status.st_mode) || fstat(target_fd, &target_status) < 0 ||
        named_status.st_dev != target_status.st_dev ||
        named_status.st_ino != target_status.st_ino || target_status.st_size < 0 ||
        (unsigned long long)target_status.st_size != parsed_original_length) {
        free(source_contents);
        close(target_fd);
        close(parent_fd);
        free(path.storage);
        fail("RetroArch configuration changed while awaiting COMMIT");
    }
    sha256_from_fd(target_fd, actual_original_sha256);
    if (strcmp(actual_original_sha256, expected_original_sha256) != 0 ||
        (mark_operation_mutation_started(), ftruncate(target_fd, 0) < 0) ||
        lseek(target_fd, 0, SEEK_SET) < 0) {
        free(source_contents);
        close(target_fd);
        close(parent_fd);
        free(path.storage);
        fail("RetroArch configuration replacement precondition failed at COMMIT");
    }

    write_fd_all(target_fd, source_contents, source_length);
    free(source_contents);
    if (fsync(target_fd) < 0 || lseek(target_fd, 0, SEEK_SET) < 0) {
        close(target_fd);
        close(parent_fd);
        free(path.storage);
        fail("flush replaced RetroArch configuration");
    }
    sha256_from_fd(target_fd, actual_destination_sha256);
    if (fstat(target_fd, &target_status) < 0 || !S_ISREG(target_status.st_mode) ||
        target_status.st_size < 0 || (size_t)target_status.st_size != source_length ||
        strcmp(actual_destination_sha256, expected_source_sha256) != 0 ||
        fstatat(parent_fd, entry_name, &named_status, AT_SYMLINK_NOFOLLOW) < 0 ||
        named_status.st_dev != target_status.st_dev ||
        named_status.st_ino != target_status.st_ino) {
        close(target_fd);
        close(parent_fd);
        free(path.storage);
        fail("replaced RetroArch configuration readback did not verify");
    }

    complete_operation_status(actual_destination_sha256,
                              (uint64_t)target_status.st_size);

    printf("REPLACED %zu %s write=complete flush=complete\n", source_length,
           actual_destination_sha256);
    fflush(stdout);
    close(target_fd);
    close(parent_fd);
    free(path.storage);
}

int main(int argc, char **argv) {
    int valid_request =
        (argc == 8 && (strcmp(argv[5], "read-file") == 0 ||
                       strcmp(argv[5], "ensure-dir") == 0 ||
                       strcmp(argv[5], "remove-file") == 0 ||
                       strcmp(argv[5], "remove-dir") == 0 ||
                       strcmp(argv[5], "operation-status") == 0)) ||
        (argc == 9 && (strcmp(argv[5], "publish") == 0 ||
                       strcmp(argv[5], "publish-directory") == 0)) ||
        (argc == 10 && strcmp(argv[5], "create-file") == 0) ||
 (argc == 11 && strcmp(argv[5], "replace-file") == 0) ||
 (argc == 13 && strcmp(argv[5], "publish-stream") == 0);
    if (!valid_request) {
fprintf(stderr, "usage: helper ROOT CANONICAL_PATH SELECTED_IDENTITY STAGE_ROOT ACTION RELATIVE_PATH PRECONDITION [SOURCE_SHA256 ...]\n");
        return 64;
    }
    int selected_root_fd = open_reviewed_selected_root(argv[1], argv[2]);
    verify_selected_identity(selected_root_fd, argv[3]);

    if (strcmp(argv[5], "read-file") == 0) {
        read_configuration_base64(selected_root_fd, argv[6], argv[7]);
    } else if (strcmp(argv[5], "ensure-dir") == 0) {
        ensure_directory(selected_root_fd, argv[6], argv[7]);
    } else if (strcmp(argv[5], "publish-directory") == 0) {
        publish_directory(selected_root_fd, argv[6], argv[7], argv[8]);
    } else if (strcmp(argv[5], "remove-file") == 0) {
        remove_entry(selected_root_fd, argv[6], false, argv[7]);
    } else if (strcmp(argv[5], "remove-dir") == 0) {
        remove_entry(selected_root_fd, argv[6], true, argv[7]);
    } else if (strcmp(argv[5], "operation-status") == 0) {
        if (strcmp(argv[7], "v1") != 0 && strcmp(argv[7], "v2") != 0) {
            errno = EINVAL;
            fail("unsupported operation status version");
        }
        query_operation_status(argv[4], argv[6], argv[7]);
    } else if (strcmp(argv[5], "publish") == 0) {
        publish_file(selected_root_fd, argv[4], argv[6], argv[7], argv[8]);
} else if (strcmp(argv[5], "create-file") == 0) {
create_file_exclusive(selected_root_fd, argv[4], argv[6], argv[7], argv[8], argv[9]);
} else if (strcmp(argv[5], "replace-file") == 0) {
    replace_configuration_in_place(selected_root_fd, argv[4], argv[6], argv[7],
                                   argv[8], argv[9], argv[10]);
    } else if (strcmp(argv[5], "publish-stream") == 0) {
        char *length_end = NULL;
        errno = 0;
        uintmax_t source_length = strtoumax(argv[10], &length_end, 10);
        if (errno != 0 || length_end == argv[10] || *length_end != '\0') {
            errno = EINVAL;
            fail("invalid reviewed ROM payload length");
        }
 publish_stream(selected_root_fd, argv[3], argv[4], argv[11], argv[12],
                argv[6], argv[7], argv[8], argv[9],
                (uint64_t)source_length);
    } else {
        fprintf(stderr, "selected-root helper rejected unsupported action\n");
        close(selected_root_fd);
        return 64;
    }
    close(selected_root_fd);
    return 0;
}
