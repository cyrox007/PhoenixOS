#include <phoenix/runtime.h>

_Static_assert(sizeof(PhoenixFileDescriptor) == 8, "размер дескриптора изменился");
_Static_assert(sizeof(PhoenixRuntimeCallResult) == 16, "размер результата изменился");

int main(void) {
    PhoenixFileDescriptor descriptor = { .slot = 1, .generation = 2 };
    PhoenixRuntimeCallResult result = { .value = descriptor.slot, .status = 0 };

    if (PHOENIX_FILE_OPEN_READ != UINT64_C(1)) {
        return 1;
    }
    if (PHOENIX_FILE_SEEK_END != UINT64_C(2)) {
        return 2;
    }
    if (PHOENIX_EINVAL != 22 || PHOENIX_ENOSYS != 38) {
        return 3;
    }
    if (PHOENIX_SOCKET_DATAGRAM != UINT64_C(1) ||
        PHOENIX_SOCKET_STREAM != UINT64_C(2) ||
        PHOENIX_SOCKET_MAX_BUFFER != UINT64_C(512) ||
        PHOENIX_ENFILE != 23 || PHOENIX_ECONNRESET != 104) {
        return 4;
    }
    PhoenixRuntimeCallResult (*send_socket)(uint64_t, const uint8_t *, uint64_t) = phoenix_socket_send;
    PhoenixRuntimeCallResult (*recv_socket)(uint64_t, uint8_t *, uint64_t) = phoenix_socket_recv;
    (void)send_socket;
    (void)recv_socket;
    return result.status != 0;
}
