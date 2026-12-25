#include "process.h"
#include <fcntl.h>

#include <stddef.h>

#include <mountlistfs.h>
#include <vfs.h>

// data is a list of mounted instances

FileSystemType mountlist_file_system_type;

void mount(FileSystem *mount_list_file_system, FileSystem *file_system,
           char *mountPoint, char *pathOffset) {
    if (mount_list_file_system->type != &mountlist_file_system_type) {
        return;
    }
    Mount *mount = malloc(sizeof(Mount));
    mount->file_system = file_system;
    mount->mountPoint = mountPoint;
    mount->pathOffset = pathOffset;
    listAdd(&file_system->mountedInstances, mount);
    listAdd((void *)&mount_list_file_system->data, mount);
}

void unmount(FileSystem *mount_list_file_system, FileSystem *file_system) {
    if (!mount_list_file_system ||
        mount_list_file_system->type != &mountlist_file_system_type ||
        !file_system) {
        return;
    }
    ListElement *to_remove = NULL;
    foreach (mount_list_file_system->data, Mount *, current_mount, {
        if (current_mount->file_system == file_system) {
            listAdd(&to_remove, current_mount);
        }
    });
    while (to_remove != NULL) {
        Mount *m = listPopFirst(&to_remove);
        listRemoveValue((ListElement **)&mount_list_file_system->data, m);
        listRemoveValue(&file_system->mountedInstances, m);
        free(m);
    }
}

bool mountlist_has_mount(FileSystem *mount_list_file_system,
                         const char *mountPoint) {
    if (!mount_list_file_system ||
        mount_list_file_system->type != &mountlist_file_system_type ||
        !mountPoint) {
        return false;
    }
    bool found = false;
    foreach (mount_list_file_system->data, Mount *, current_mount, {
        if (stringEquals(current_mount->mountPoint, (char *)mountPoint)) {
            found = true;
            break;
        }
    });
    return found;
}

void clean_path(char *path) {
    // cleans the path in place by shortening it as much as possible
    if (!path || !*path) {
        return;
    }

    char *src = path;
    char *dst = path;

    while (*src) {
        // Skip multiple slashes
        while (*src == '/') {
            src++;
        }
        *dst++ = '/';
        if (!*src) {
            break;
        }

        // Check for current directory
        if (*src == '.' && (src[1] == '/' || !src[1])) {
            src++;
            continue;
        }

        // Check for parent directory
        if (*src == '.' && src[1] == '.' && (src[2] == '/' || !src[2])) {
            src += 2;
            // Go back one directory if possible
            if (dst > path + 1) {
                dst--;
                while (dst > path + 1 && *(dst - 1) != '/') {
                    dst--;
                }
            }
            continue;
        }

        // Copy path component
        while (*src && *src != '/') {
            *dst++ = *src++;
        }
    }

    // Remove trailing slash (except for root)
    if (dst > path + 1 && *(dst - 1) == '/') {
        dst--;
    }
    *dst = '\0';
}

enum MountlistGetStage {
    MOUNTLIST_GET_PRE = 0,
    MOUNTLIST_GET_FILE,
    MOUNTLIST_READ_SYMLINK,
    MOUNTLIST_READ_SYMLINK_POST,
    MOUNTLIST_GET_POST,
};

struct MountlistGetState {
    enum MountlistGetStage stage;
    char *current_path;
    void *fs_scratchpad;
    char *symlink_read;
};

char *mountlist_lookup(FileSystem *file_system, char *path, Mount **mount) {
    uint32_t current_match_length = 0;
    uint32_t best_consumed = 0;
    foreach (file_system->data, Mount *, current_mount, {
        uint32_t mp_len = strlen(current_mount->mountPoint);
        uint32_t match_length = 0;
        bool matches = true;
        while (match_length < mp_len) {
            if (current_mount->mountPoint[match_length] != path[match_length]) {
                if (match_length == mp_len - 1 &&
                    current_mount->mountPoint[match_length] == '/' &&
                    path[match_length] == '\0') {
                    break;
                }
                matches = false;
                break;
            }
            match_length++;
        }
        if (!matches) {
            continue;
        }
        if (mp_len > current_match_length) {
            *mount = current_mount;
            current_match_length = mp_len;
            best_consumed = match_length;
        }
    })
        ;
    if (!mount || !*mount) {
        return NULL;
    }
    return combineStrings((*mount)->pathOffset, path + best_consumed);
}

uint32_t get_last_slash_position(char *string) {
    uint32_t result = strlen(string);
    if (!result) {
        return 0;
    }
    result--;
    while (result && string[result] != '/') {
        result--;
    }
    return result;
}

FileOperationStatus mountlist_get_file(FileSystem *file_system, char *path,
                                       struct ProcessThread *thread,
                                       File **result, void **scratchpad,
                                       uint32_t options) {
    if (!*scratchpad) {
        *scratchpad = malloc(sizeof(struct MountlistGetState));
        struct MountlistGetState *init_state = *scratchpad;
        init_state->stage = MOUNTLIST_GET_PRE;
        init_state->current_path = NULL;
        init_state->fs_scratchpad = NULL;
        init_state->symlink_read = NULL;
    }
    struct MountlistGetState *state = *scratchpad;
    switch (state->stage) {
    case MOUNTLIST_GET_PRE:
        clean_path(path);
        state->current_path = malloc(strlen(path) + 2);
        memcpy(path, state->current_path, strlen(path));
        state->current_path[strlen(path)] = 0;
        state->current_path[strlen(path) + 1] = 0; // no remainder for start
        state->fs_scratchpad = NULL;

        state->stage = MOUNTLIST_GET_FILE;
        // fallthrough
    case MOUNTLIST_GET_FILE:
        Mount *mount = NULL;
        char *real_path =
            mountlist_lookup(file_system, state->current_path, &mount);
        if (!real_path) {
            *result = NULL;
            state->stage = MOUNTLIST_GET_POST;
            goto end;
        }
        uint32_t lookup_options = options;
        if (state->current_path[strlen(state->current_path) + 1]) {
            lookup_options |= VFS_LOOKUP_PARENT_ONLY;
        }
        FileOperationStatus status = mount->file_system->type->getFile(
            mount->file_system, real_path, thread, result,
            &state->fs_scratchpad, lookup_options);
        free(real_path);
        if (status != FILE_OPERATION_DONE) {
            // fs should schedule us at some point
            return status;
        }
        state->fs_scratchpad = NULL;
        if (*result) {
            if ((*result)->type != FILE_TYPE_SYMLINK) {
                if (state->current_path[strlen(state->current_path) + 1]) {
                    // we have remainder but no match
                    *result = NULL;
                }
                state->stage = MOUNTLIST_GET_POST;
                goto end;
            }
            if ((options & O_SYMLINK) &&
                !state->current_path[strlen(state->current_path) + 1]) {
                state->stage = MOUNTLIST_GET_POST;
                goto end;
            }
            state->symlink_read = NULL;
            state->stage = MOUNTLIST_READ_SYMLINK;
            break;
        }
        // file wasn't found, need to go back a step.
        uint32_t last_slash_position =
            get_last_slash_position(state->current_path);
        if (last_slash_position == 0) {
            *result = NULL;
            state->stage = MOUNTLIST_GET_POST;
            goto end;
        }
        // put together current remainder so /a/b\0c -> /a\0b/c
        if (state->current_path[strlen(state->current_path) + 1]) {
            state->current_path[strlen(state->current_path)] = '/';
        }
        state->current_path[last_slash_position] = 0;
        break;
    case MOUNTLIST_READ_SYMLINK:
        state->symlink_read = malloc(1024);
        memset(state->symlink_read, 0, 1024);
        uint32_t bytes_read;
        (*result)->file_system->type->read(*result, state->symlink_read, 1024,
                                           0, thread, NULL, &bytes_read);
        state->stage = MOUNTLIST_READ_SYMLINK_POST;
        return FILE_OPERATION_WILL_SCHEDULE;
    case MOUNTLIST_READ_SYMLINK_POST: {
        char *new = NULL;
        char *remainder = state->current_path + strlen(state->current_path) + 1;
        bool has_remainder = (remainder[0] != '\0');

        if (state->symlink_read[0] == '/') {
            if (has_remainder) {
                uint32_t sym_len = strlen(state->symlink_read);
                if (sym_len > 0 && state->symlink_read[sym_len - 1] == '/') {
                    new = combineStrings(state->symlink_read, remainder);
                } else {
                    char *tmp = combineStrings(state->symlink_read, "/");
                    new = combineStrings(tmp, remainder);
                    free(tmp);
                }
            } else {
                new = combineStrings(state->symlink_read, "");
            }
        } else {
            last_slash_position = get_last_slash_position(state->current_path);
            if (last_slash_position == 0) {
                char *base = combineStrings("/", state->symlink_read);
                if (has_remainder) {
                    char *tmp = combineStrings(base, "/");
                    new = combineStrings(tmp, remainder);
                    free(base);
                    free(tmp);
                } else {
                    new = base;
                }
            } else {
                state->current_path[last_slash_position] = 0;
                char *tmp1 = combineStrings(state->current_path, "/");
                char *tmp2 = combineStrings(tmp1, state->symlink_read);
                free(tmp1);
                if (has_remainder) {
                    char *tmp3 = combineStrings(tmp2, "/");
                    new = combineStrings(tmp3, remainder);
                    free(tmp2);
                    free(tmp3);
                } else {
                    new = tmp2;
                }
            }
        }

        free(state->current_path);
        state->current_path = malloc(strlen(new) + 2);
        memcpy(new, state->current_path, strlen(new) + 1);
        state->current_path[strlen(new) + 1] = 0;
        clean_path(state->current_path);
        free(new);

        free(state->symlink_read);
        state->symlink_read = NULL;
        *result = NULL;

        state->stage = MOUNTLIST_GET_FILE;
        break;
    }
    case MOUNTLIST_GET_POST:
    end:
        if (state->symlink_read) {
            free(state->symlink_read);
            state->symlink_read = NULL;
        }
        free(state->current_path);
        free(state);
        *scratchpad = NULL;
        return FILE_OPERATION_DONE;
    }
    listAdd(&threads_to_process, thread);
    return FILE_OPERATION_WILL_SCHEDULE;
}

FileSystemType mountlist_file_system_type = {
    .getFile = mountlist_get_file,
};

FileSystem *create_mount_list_file_system() {
    FileSystem *fs = malloc(sizeof(FileSystem));
    fs->data = NULL;
    fs->name = "Mountlist";
    fs->mountedInstances = NULL;
    fs->type = &mountlist_file_system_type;
    return fs;
}
