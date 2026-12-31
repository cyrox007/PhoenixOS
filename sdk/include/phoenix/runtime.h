#ifndef PHOENIX_RUNTIME_H
#define PHOENIX_RUNTIME_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define PHOENIX_FILE_OPEN_READ (UINT64_C(1) << 0)
#define PHOENIX_FILE_OPEN_WRITE (UINT64_C(1) << 1)
#define PHOENIX_FILE_OPEN_CREATE (UINT64_C(1) << 2)
#define PHOENIX_FILE_OPEN_TRUNCATE (UINT64_C(1) << 3)

#define PHOENIX_FILE_SEEK_START UINT64_C(0)
#define PHOENIX_FILE_SEEK_CURRENT UINT64_C(1)
#define PHOENIX_FILE_SEEK_END UINT64_C(2)

#define PHOENIX_FILE_READY_READ (UINT64_C(1) << 0)
#define PHOENIX_FILE_READY_WRITE (UINT64_C(1) << 1)
#define PHOENIX_FILE_READY_ERROR (UINT64_C(1) << 2)
#define PHOENIX_FILE_READY_HANGUP (UINT64_C(1) << 3)

#define PHOENIX_EIO 5
#define PHOENIX_EAGAIN 11
#define PHOENIX_EINVAL 22
#define PHOENIX_ENFILE 23
#define PHOENIX_ECONNRESET 104
#define PHOENIX_ENOSYS 38

typedef struct PhoenixFileDescriptor {
    uint32_t slot;
    uint32_t generation;
} PhoenixFileDescriptor;

typedef struct PhoenixRuntimeCallResult {
    uint64_t value;
    uint64_t status;
} PhoenixRuntimeCallResult;

PhoenixRuntimeCallResult phoenix_file_open(
    const uint8_t *path,
    uint64_t path_length,
    uint64_t flags
);

PhoenixRuntimeCallResult phoenix_file_read(
    PhoenixFileDescriptor descriptor,
    uint8_t *buffer,
    uint64_t buffer_length
);

PhoenixRuntimeCallResult phoenix_file_write(
    PhoenixFileDescriptor descriptor,
    const uint8_t *buffer,
    uint64_t buffer_length
);

PhoenixRuntimeCallResult phoenix_file_seek(
    PhoenixFileDescriptor descriptor,
    int64_t offset,
    uint64_t origin
);

PhoenixRuntimeCallResult phoenix_file_close(PhoenixFileDescriptor descriptor);

PhoenixRuntimeCallResult phoenix_file_poll(
    PhoenixFileDescriptor descriptor,
    uint64_t events
);

/* Native experimental socket ABI (not POSIX); IPv4 argument in network byte order. */
#define PHOENIX_SOCKET_DATAGRAM UINT64_C(1)
#define PHOENIX_SOCKET_STREAM UINT64_C(2)
#define PHOENIX_SOCKET_MAX_BUFFER UINT64_C(512)
#define PHOENIX_NETWORK_GET_STATUS UINT64_C(0)
#define PHOENIX_NETWORK_GET_LOCAL_IPV4 UINT64_C(1)
#define PHOENIX_NETWORK_GET_PEER_IPV4 UINT64_C(2)
#define PHOENIX_NETWORK_SET_LOOPBACK UINT64_C(3)
#define PHOENIX_NETWORK_STATUS_LOOPBACK_ENABLED UINT64_C(1)
#define PHOENIX_NETWORK_STATUS_LINK_SHIFT UINT64_C(1)
PhoenixRuntimeCallResult phoenix_network_control(uint64_t capability, uint64_t operation, uint64_t value);

PhoenixRuntimeCallResult phoenix_socket_create(uint64_t capability, uint64_t kind);
PhoenixRuntimeCallResult phoenix_socket_bind(uint64_t handle, uint64_t port);
PhoenixRuntimeCallResult phoenix_socket_connect(uint64_t handle, uint64_t ip, uint64_t port);
PhoenixRuntimeCallResult phoenix_socket_listen(uint64_t handle, uint64_t ip, uint64_t port);
PhoenixRuntimeCallResult phoenix_socket_accept(uint64_t handle);
PhoenixRuntimeCallResult phoenix_socket_send(uint64_t handle, const uint8_t *data, uint64_t len);
PhoenixRuntimeCallResult phoenix_socket_recv(uint64_t handle, uint8_t *data, uint64_t len);
PhoenixRuntimeCallResult phoenix_socket_close(uint64_t handle);

int32_t phoenix_errno_from_status(uint64_t status);

#ifdef __cplusplus
}
#endif

#endif
