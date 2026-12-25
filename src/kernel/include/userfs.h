#ifndef USERFS_H
#define USERFS_H

#include <stdint.h>
#include <vfs.h>

#define USERFS_OP_OPEN  1
#define USERFS_OP_READ  2
#define USERFS_OP_WRITE 3
#define USERFS_OP_CLOSE 4

typedef struct __attribute__((packed)) {
    uint32_t req_id;
    uint32_t op;
    uint64_t handle;
    uint32_t offset;
    uint32_t size;
    uint32_t flags;
} UserFsRequestHeader;

typedef struct __attribute__((packed)) {
    uint32_t req_id;
    int32_t status;
    uint64_t handle;
    uint32_t file_type;
    uint32_t file_size;
    uint32_t payload_len;
} UserFsResponseHeader;

extern FileSystem userfs_ctrl_file_system;
extern File *userfs_create_mount(FileSystem *mount_list, char *mount_point);

#endif // USERFS_H
