#include <errno.h>
#include <mountlistfs.h>
#include <process.h>
#include <stddef.h>
#include <sys/stat.h>
#include <userfs.h>
#include <util.h>
#include <vfs.h>

typedef struct UserFsPendingReq {
    uint32_t req_id;
    uint32_t op;
    ProcessThread *thread;
    bool done;
    File *result_file;
    void *data_buffer;
    uint32_t max_size;
    uint32_t *bytes_out;
} UserFsPendingReq;

typedef struct UserFs {
    FileSystem;
    FileSystem *mount_list;
    char *mount_point;
    bool unmounted;
    uint32_t next_req_id;
    uint32_t open_files_count;
    uint32_t active_open_reqs;
    FiFoData req_fifo;
    ListElement *pending_requests;
    uint8_t *resp_accum;
    uint32_t resp_accum_len;
    uint32_t resp_accum_cap;
} UserFs;

typedef struct UserFsFile {
    File;
    uint64_t handle;
    uint32_t size;
} UserFsFile;

static void userfs_maybe_free(UserFs *userfs) {
    if (!userfs->unmounted) {
        return;
    }
    if (userfs->open_files_count > 0 || userfs->active_open_reqs > 0 ||
        userfs->pending_requests != NULL) {
        return;
    }
    if (userfs->resp_accum) {
        free(userfs->resp_accum);
        userfs->resp_accum = NULL;
    }
    if (userfs->mount_point) {
        free(userfs->mount_point);
        userfs->mount_point = NULL;
    }
    free(userfs);
}

static void userfs_enqueue_request(UserFs *userfs, UserFsRequestHeader *hdr,
                                   const void *payload, uint32_t payload_len) {
    uint32_t total = sizeof(UserFsRequestHeader) + payload_len;
    uint8_t *buf = malloc(total);
    memcpy(hdr, buf, sizeof(UserFsRequestHeader));
    if (payload_len > 0 && payload != NULL) {
        memcpy((void *)payload, buf + sizeof(UserFsRequestHeader), payload_len);
    }
    fifo_write_descriptor(&userfs->req_fifo, buf, total);
    free(buf);
}

static FileOperationStatus userfs_get_file(FileSystem *file_system, char *path,
                                           ProcessThread *thread, File **result,
                                           void **scratchpad,
                                           uint32_t options) {
    UserFs *userfs = (UserFs *)file_system;
    if (*scratchpad == NULL) {
        if (userfs->unmounted || (options & VFS_LOOKUP_PARENT_ONLY)) {
            *result = NULL;
            return FILE_OPERATION_DONE;
        }
        UserFsPendingReq *req = malloc(sizeof(UserFsPendingReq));
        memset(req, 0, sizeof(UserFsPendingReq));
        req->req_id = userfs->next_req_id++;
        req->op = USERFS_OP_OPEN;
        req->thread = thread;
        req->done = false;
        req->result_file = NULL;

        userfs->active_open_reqs++;
        listAdd(&userfs->pending_requests, req);
        *scratchpad = req;

        uint32_t path_len = strlen(path);
        UserFsRequestHeader hdr;
        memset(&hdr, 0, sizeof(hdr));
        hdr.req_id = req->req_id;
        hdr.op = USERFS_OP_OPEN;
        hdr.handle = 0;
        hdr.offset = 0;
        hdr.size = path_len;
        hdr.flags = options;

        userfs_enqueue_request(userfs, &hdr, path, path_len);
        return FILE_OPERATION_WILL_SCHEDULE;
    }

    UserFsPendingReq *req = (UserFsPendingReq *)(*scratchpad);
    if (!req->done) {
        return FILE_OPERATION_WILL_SCHEDULE;
    }

    *result = req->result_file;
    *scratchpad = NULL;
    free(req);
    userfs->active_open_reqs--;
    userfs_maybe_free(userfs);
    return FILE_OPERATION_DONE;
}

static int userfs_create(File *directory, char *name, enum FileType type) {
    (void)directory;
    (void)name;
    (void)type;
    return -1;
}

static void userfs_read(File *file, void *data, uint32_t size, uint32_t offset,
                        ProcessThread *thread, FileDescriptor *descriptor,
                        uint32_t *bytes_read) {
    (void)descriptor;
    UserFsFile *ufile = (UserFsFile *)file;
    UserFs *userfs = (UserFs *)file->file_system;

    if (userfs->unmounted) {
        *bytes_read = (uint32_t)(int32_t)(-EIO);
        if (thread) {
            listAdd(&threads_to_process, thread);
        }
        return;
    }

    UserFsPendingReq *req = malloc(sizeof(UserFsPendingReq));
    memset(req, 0, sizeof(UserFsPendingReq));
    req->req_id = userfs->next_req_id++;
    req->op = USERFS_OP_READ;
    req->thread = thread;
    req->data_buffer = data;
    req->max_size = size;
    req->bytes_out = bytes_read;

    listAdd(&userfs->pending_requests, req);

    UserFsRequestHeader hdr;
    memset(&hdr, 0, sizeof(hdr));
    hdr.req_id = req->req_id;
    hdr.op = USERFS_OP_READ;
    hdr.handle = ufile->handle;
    hdr.offset = offset;
    hdr.size = size;
    hdr.flags = 0;

    userfs_enqueue_request(userfs, &hdr, NULL, 0);
}

static void userfs_write(File *file, void *data, uint32_t size, uint32_t offset,
                         ProcessThread *thread, FileDescriptor *descriptor,
                         uint32_t *bytes_written) {
    (void)descriptor;
    UserFsFile *ufile = (UserFsFile *)file;
    UserFs *userfs = (UserFs *)file->file_system;

    if (userfs->unmounted) {
        *bytes_written = (uint32_t)(int32_t)(-EIO);
        if (thread) {
            listAdd(&threads_to_process, thread);
        }
        return;
    }

    UserFsPendingReq *req = malloc(sizeof(UserFsPendingReq));
    memset(req, 0, sizeof(UserFsPendingReq));
    req->req_id = userfs->next_req_id++;
    req->op = USERFS_OP_WRITE;
    req->thread = thread;
    req->bytes_out = bytes_written;

    listAdd(&userfs->pending_requests, req);

    UserFsRequestHeader hdr;
    memset(&hdr, 0, sizeof(hdr));
    hdr.req_id = req->req_id;
    hdr.op = USERFS_OP_WRITE;
    hdr.handle = ufile->handle;
    hdr.offset = offset;
    hdr.size = size;
    hdr.flags = 0;

    userfs_enqueue_request(userfs, &hdr, data, size);
}

static uint32_t userfs_getattr(File *file, struct stat *stbuf,
                               ProcessThread *thread) {
    (void)thread;
    UserFsFile *ufile = (UserFsFile *)file;
    memset(stbuf, 0, sizeof(struct stat));
    if (ufile->type == FILE_TYPE_DIRECTORY) {
        stbuf->st_mode = S_IFDIR | 0755;
    } else if (ufile->type == FILE_TYPE_SYMLINK) {
        stbuf->st_mode = S_IFLNK | 0777;
    } else if (ufile->type == FILE_TYPE_FIFO) {
        stbuf->st_mode = S_IFIFO | 0666;
    } else {
        stbuf->st_mode = S_IFREG | 0666;
    }
    stbuf->st_size = ufile->size;
    return 0;
}

static void userfs_close(File *file, FileDescriptor *descriptor) {
    (void)descriptor;
    if (file->file_descriptors != NULL) {
        return;
    }
    UserFsFile *ufile = (UserFsFile *)file;
    UserFs *userfs = (UserFs *)file->file_system;

    if (!userfs->unmounted) {
        UserFsRequestHeader hdr;
        memset(&hdr, 0, sizeof(hdr));
        hdr.req_id = userfs->next_req_id++;
        hdr.op = USERFS_OP_CLOSE;
        hdr.handle = ufile->handle;
        hdr.offset = 0;
        hdr.size = 0;
        hdr.flags = 0;
        userfs_enqueue_request(userfs, &hdr, NULL, 0);
    }

    free(ufile);
    userfs->open_files_count--;
    userfs_maybe_free(userfs);
}

static FileSystemType userfs_type = {
    .getFile = userfs_get_file,
    .create = userfs_create,
    .write = userfs_write,
    .read = userfs_read,
    .getattr = userfs_getattr,
    .close = userfs_close,
};

// --- Control channel (/kernel/mount/<path>) ---

static void userfs_handle_response(UserFs *userfs, UserFsResponseHeader *hdr,
                                   uint8_t *payload) {
    UserFsPendingReq *req = NULL;
    foreach (userfs->pending_requests, UserFsPendingReq *, entry, {
        if (entry->req_id == hdr->req_id) {
            req = entry;
            break;
        }
    });
    if (!req) {
        return;
    }
    listRemoveValue(&userfs->pending_requests, req);

    if (req->op == USERFS_OP_OPEN) {
        if (hdr->status >= 0) {
            UserFsFile *ufile = malloc(sizeof(UserFsFile));
            memset(ufile, 0, sizeof(UserFsFile));
            ufile->file_system = (FileSystem *)userfs;
            ufile->type = (enum FileType)hdr->file_type;
            ufile->handle = hdr->handle;
            ufile->size = hdr->file_size;
            ufile->file_descriptors = NULL;
            userfs->open_files_count++;
            req->result_file = (File *)ufile;
        } else {
            req->result_file = NULL;
        }
        req->done = true;
        if (req->thread) {
            listAdd(&threads_to_process, req->thread);
        }
    } else if (req->op == USERFS_OP_READ) {
        if (hdr->status < 0) {
            *req->bytes_out = (uint32_t)hdr->status;
        } else {
            uint32_t to_copy = MIN(hdr->payload_len, req->max_size);
            if (to_copy > 0 && payload != NULL) {
                memcpy(payload, req->data_buffer, to_copy);
            }
            *req->bytes_out = to_copy;
        }
        ProcessThread *t = req->thread;
        free(req);
        if (t) {
            listAdd(&threads_to_process, t);
        }
    } else if (req->op == USERFS_OP_WRITE) {
        *req->bytes_out = (uint32_t)hdr->status;
        ProcessThread *t = req->thread;
        free(req);
        if (t) {
            listAdd(&threads_to_process, t);
        }
    } else {
        free(req);
    }
}

static void userfs_ctrl_read(File *file, void *data, uint32_t size,
                             uint32_t offset, ProcessThread *thread,
                             FileDescriptor *descriptor, uint32_t *bytes_read) {
    (void)offset;
    (void)descriptor;
    UserFs *userfs = (UserFs *)file->data;
    fifo_read(data, size, &userfs->req_fifo, thread, bytes_read);
}

static void userfs_ctrl_write(File *file, void *data, uint32_t size,
                              uint32_t offset, ProcessThread *thread,
                              FileDescriptor *descriptor,
                              uint32_t *bytes_written) {
    (void)offset;
    (void)descriptor;
    UserFs *userfs = (UserFs *)file->data;

    if (size > 0) {
        uint32_t needed = userfs->resp_accum_len + size;
        if (needed > userfs->resp_accum_cap) {
            uint32_t new_cap = userfs->resp_accum_cap ? userfs->resp_accum_cap * 2 : 512;
            while (new_cap < needed) {
                new_cap *= 2;
            }
            uint8_t *new_buf = malloc(new_cap);
            if (userfs->resp_accum && userfs->resp_accum_len > 0) {
                memcpy(userfs->resp_accum, new_buf, userfs->resp_accum_len);
            }
            if (userfs->resp_accum) {
                free(userfs->resp_accum);
            }
            userfs->resp_accum = new_buf;
            userfs->resp_accum_cap = new_cap;
        }
        memcpy(data, userfs->resp_accum + userfs->resp_accum_len, size);
        userfs->resp_accum_len += size;

        while (userfs->resp_accum_len >= sizeof(UserFsResponseHeader)) {
            UserFsResponseHeader hdr;
            memcpy(userfs->resp_accum, &hdr, sizeof(UserFsResponseHeader));
            uint32_t frame_len = sizeof(UserFsResponseHeader) + hdr.payload_len;
            if (userfs->resp_accum_len < frame_len) {
                break;
            }
            uint8_t *payload = userfs->resp_accum + sizeof(UserFsResponseHeader);
            userfs_handle_response(userfs, &hdr, payload);

            uint32_t remaining = userfs->resp_accum_len - frame_len;
            if (remaining > 0) {
                uint8_t *tmp = malloc(remaining);
                memcpy(userfs->resp_accum + frame_len, tmp, remaining);
                memcpy(tmp, userfs->resp_accum, remaining);
                free(tmp);
            }
            userfs->resp_accum_len = remaining;
        }
    }

    *bytes_written = size;
    if (thread) {
        listAdd(&threads_to_process, thread);
    }
}

static uint32_t userfs_ctrl_getattr(File *file, struct stat *stbuf,
                                    ProcessThread *thread) {
    (void)file;
    (void)thread;
    memset(stbuf, 0, sizeof(struct stat));
    stbuf->st_mode = S_IFCHR | 0600;
    stbuf->st_size = 0;
    return 0;
}

static void userfs_ctrl_close(File *file, FileDescriptor *descriptor) {
    (void)descriptor;
    if (file->file_descriptors != NULL) {
        return;
    }

    UserFs *userfs = (UserFs *)file->data;
    free(file);

    userfs->unmounted = true;
    unmount(userfs->mount_list, (FileSystem *)userfs);

    // Fail any in-flight client requests cleanly
    while (userfs->pending_requests != NULL) {
        UserFsPendingReq *req = listPopFirst(&userfs->pending_requests);
        if (req->op == USERFS_OP_OPEN) {
            req->result_file = NULL;
            req->done = true;
            if (req->thread) {
                listAdd(&threads_to_process, req->thread);
            }
        } else {
            if (req->bytes_out) {
                *req->bytes_out = (uint32_t)(int32_t)(-EIO);
            }
            ProcessThread *t = req->thread;
            free(req);
            if (t) {
                listAdd(&threads_to_process, t);
            }
        }
    }

    // Drain any unread requests in req_fifo
    while (userfs->req_fifo.queue != NULL) {
        typedef struct {
            uint32_t length;
            void *data;
        } PipeDataLocal;
        PipeDataLocal *entry = listPopFirst(&userfs->req_fifo.queue);
        if (entry) {
            if (entry->data) {
                free(entry->data);
            }
            free(entry);
        }
    }

    userfs_maybe_free(userfs);
}

static FileSystemType userfs_ctrl_type = {
    .getFile = NULL,
    .create = NULL,
    .write = userfs_ctrl_write,
    .read = userfs_ctrl_read,
    .getattr = userfs_ctrl_getattr,
    .close = userfs_ctrl_close,
};

FileSystem userfs_ctrl_file_system = {
    .name = "USERFS_CTRL",
    .type = &userfs_ctrl_type,
    .mountedInstances = NULL,
    .data = NULL,
};

File *userfs_create_mount(FileSystem *mount_list, char *mount_point) {
    if (!mount_list || !mount_point || mount_point[0] != '/' ||
        mount_point[1] == '\0') {
        return NULL;
    }

    uint32_t len = strlen(mount_point);
    char *normalized;
    if (mount_point[len - 1] == '/') {
        normalized = combineStrings("", mount_point);
    } else {
        normalized = combineStrings(mount_point, "/");
    }

    if (mountlist_has_mount(mount_list, normalized)) {
        free(normalized);
        return NULL;
    }

    UserFs *userfs = malloc(sizeof(UserFs));
    memset(userfs, 0, sizeof(UserFs));
    userfs->name = "USERFS";
    userfs->type = &userfs_type;
    userfs->mountedInstances = NULL;
    userfs->data = NULL;
    userfs->mount_list = mount_list;
    userfs->mount_point = normalized;
    userfs->unmounted = false;
    userfs->next_req_id = 1;

    mount(mount_list, (FileSystem *)userfs, normalized, "/");

    File *ctrl_file = malloc(sizeof(File));
    memset(ctrl_file, 0, sizeof(File));
    ctrl_file->file_system = &userfs_ctrl_file_system;
    ctrl_file->type = FILE_TYPE_FILE;
    ctrl_file->data = userfs;
    ctrl_file->file_descriptors = NULL;

    return ctrl_file;
}
