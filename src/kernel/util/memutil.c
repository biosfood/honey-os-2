#include <util.h>

void memcpy(void *source, void *destination, uint32_t size) {
    uint32_t dwords = size / 4;
    uint32_t bytes = size % 4;
    asm volatile(
        "rep movsl\n"
        "movl %3, %%ecx\n"
        "rep movsb\n"
        : "+S"(source), "+D"(destination), "+c"(dwords)
        : "r"(bytes)
        : "memory"
    );
}

void memset(void *_target, uint8_t byte, uint32_t size) {
    uint32_t dwords = size / 4;
    uint32_t bytes = size % 4;
    uint32_t val = (uint32_t)byte | ((uint32_t)byte << 8) | ((uint32_t)byte << 16) | ((uint32_t)byte << 24);
    asm volatile(
        "rep stosl\n"
        "movl %3, %%ecx\n"
        "rep stosb\n"
        : "+D"(_target), "+c"(dwords)
        : "a"(val), "r"(bytes)
        : "memory"
    );
}
