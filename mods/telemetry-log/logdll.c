/*
 * telemetry-log.dll
 *
 * Hooks the game's WSASendTo/WSARecvFrom imports and writes every datagram to
 * a binary log, with a monotonic timestamp taken in-process. That records the
 * bytes before the network can drop, duplicate or reorder them, so the log can
 * be compared with the server's capture.
 *
 * Build: see build.ps1 (32-bit, ws2_32.lib).
 *
 * Log format, all little-endian:
 *   header: magic 'STLM', u16 version, u16 header size, u64 qpc frequency,
 *           u32 pid, u32 max payload, u32 image base; from version 3 also
 *           u64 wall clock (FILETIME, UTC) and u64 qpc, read together, to
 *           line records up with other logs (the overlay's) by time
 *   record: u64 qpc, i32 result, u32 length, u32 total, u8 direction (0=send,
 *           1=recv), u8 family, u16 port (host order), u32 address[4]
 *           (network order; IPv4 in address[0]), u32 caller RVA, then
 *           `length` payload bytes. A result of -2 marks an overlapped send
 *           recorded when it was submitted, before its completion.
 */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <intrin.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#pragma comment(lib, "ws2_32.lib")

#define LOG_MAGIC 0x4D4C5453u /* 'STLM' */
#define LOG_VERSION 3
#define MAX_PAYLOAD 4096

typedef int(WSAAPI *SendToFn)(SOCKET, LPWSABUF, DWORD, LPDWORD, DWORD, const struct sockaddr *, int,
                              LPWSAOVERLAPPED, LPWSAOVERLAPPED_COMPLETION_ROUTINE);
typedef int(WSAAPI *RecvFromFn)(SOCKET, LPWSABUF, DWORD, LPDWORD, LPDWORD, struct sockaddr *, LPINT,
                                LPWSAOVERLAPPED, LPWSAOVERLAPPED_COMPLETION_ROUTINE);

#pragma pack(push, 1)
typedef struct {
    uint32_t magic;
    uint16_t version;
    uint16_t header_size;
    uint64_t frequency;
    uint32_t pid;
    uint32_t max_payload;
    uint32_t image_base;
    uint64_t wall_clock; /* FILETIME, UTC */
    uint64_t wall_qpc;   /* the performance counter read with it */
} LogHeader;

typedef struct {
    uint64_t qpc;
    int32_t result;
    uint32_t length;
    uint32_t total;
    uint8_t direction;
    uint8_t family;
    uint16_t port;
    uint32_t address[4];
    uint32_t caller;
} LogRecord;
#pragma pack(pop)

static HMODULE g_module;
static uint32_t g_image_base;
static HANDLE g_file = INVALID_HANDLE_VALUE;
static SRWLOCK g_lock = SRWLOCK_INIT;
static SendToFn g_send_to;
static RecvFromFn g_recv_from;

static void fill_address(const struct sockaddr *address, int length, uint8_t *family, uint16_t *port,
                         uint32_t words[4]) {
    memset(words, 0, sizeof(uint32_t) * 4);
    *family = 0;
    *port = 0;
    if (address == NULL)
        return;
    if (address->sa_family == AF_INET && length >= (int)sizeof(struct sockaddr_in)) {
        const struct sockaddr_in *in = (const struct sockaddr_in *)address;
        *family = AF_INET;
        *port = ntohs(in->sin_port);
        words[0] = in->sin_addr.S_un.S_addr;
    } else if (address->sa_family == AF_INET6 && length >= (int)sizeof(struct sockaddr_in6)) {
        const struct sockaddr_in6 *in6 = (const struct sockaddr_in6 *)address;
        *family = AF_INET6;
        *port = ntohs(in6->sin6_port);
        memcpy(words, &in6->sin6_addr, 16);
    }
}

static void write_record(uint8_t direction, int result, DWORD total, const struct sockaddr *peer, int peer_length,
                         const char *payload, size_t payload_length, uint32_t caller) {
    if (g_file == INVALID_HANDLE_VALUE)
        return;
    LogRecord record;
    memset(&record, 0, sizeof(record));
    QueryPerformanceCounter((LARGE_INTEGER *)&record.qpc);
    record.result = result;
    record.total = total;
    record.direction = direction;
    record.caller = caller;
    fill_address(peer, peer_length, &record.family, &record.port, record.address);
    record.length = (uint32_t)(payload_length > MAX_PAYLOAD ? MAX_PAYLOAD : payload_length);

    /* One write per datagram keeps records together without a CRT buffer. */
    char buffer[sizeof(LogRecord) + MAX_PAYLOAD];
    memcpy(buffer, &record, sizeof(record));
    if (record.length > 0 && payload != NULL)
        memcpy(buffer + sizeof(record), payload, record.length);

    AcquireSRWLockExclusive(&g_lock);
    if (g_file != INVALID_HANDLE_VALUE) {
        DWORD written = 0;
        WriteFile(g_file, buffer, (DWORD)(sizeof(record) + record.length), &written, NULL);
    }
    ReleaseSRWLockExclusive(&g_lock);
}

static void collect(const WSABUF *buffers, DWORD count, char *out, size_t *length) {
    size_t used = 0;
    for (DWORD i = 0; i < count && used < MAX_PAYLOAD; i++) {
        size_t take = buffers[i].len;
        if (take > MAX_PAYLOAD - used)
            take = MAX_PAYLOAD - used;
        if (buffers[i].buf != NULL && take > 0) {
            memcpy(out + used, buffers[i].buf, take);
            used += take;
        }
    }
    *length = used;
}

static int WSAAPI hook_send_to(SOCKET socket, LPWSABUF buffers, DWORD count, LPDWORD sent, DWORD flags,
                               const struct sockaddr *to, int to_length, LPWSAOVERLAPPED overlapped,
                               LPWSAOVERLAPPED_COMPLETION_ROUTINE completion) {
    uint32_t caller = (uint32_t)((uintptr_t)_ReturnAddress() - (uintptr_t)g_image_base);
    if (overlapped != NULL) {
        /* Overlapped sends are the normal path for Quazal. The buffers are
           only guaranteed valid until the call returns, so snapshot them now;
           the result arrives later, so record -2 ("in flight"). */
        char payload[MAX_PAYLOAD];
        size_t length = 0;
        collect(buffers, count, payload, &length);
        write_record(0, -2, (DWORD)length, to, to_length, payload, length, caller);
    }
    int result = g_send_to(socket, buffers, count, sent, flags, to, to_length, overlapped, completion);
    /* Only a synchronous, completed send has a result and a sent count. */
    if (overlapped == NULL) {
        char payload[MAX_PAYLOAD];
        size_t length = 0;
        DWORD total = (result == 0 && sent != NULL) ? *sent : 0;
        collect(buffers, count, payload, &length);
        if (length > total)
            length = total;
        write_record(0, result, total, to, to_length, payload, length, caller);
    }
    return result;
}

static int WSAAPI hook_recv_from(SOCKET socket, LPWSABUF buffers, DWORD count, LPDWORD received, LPDWORD flags,
                                 struct sockaddr *from, LPINT from_length, LPWSAOVERLAPPED overlapped,
                                 LPWSAOVERLAPPED_COMPLETION_ROUTINE completion) {
    int result = g_recv_from(socket, buffers, count, received, flags, from, from_length, overlapped, completion);
    if (overlapped == NULL && result == 0) {
        char payload[MAX_PAYLOAD];
        size_t length = 0;
        DWORD total = received != NULL ? *received : 0;
        collect(buffers, count, payload, &length);
        if (length > total)
            length = total;
        uint32_t caller = (uint32_t)((uintptr_t)_ReturnAddress() - (uintptr_t)g_image_base);
        write_record(1, result, total, from, from_length != NULL ? *from_length : 0, payload, length, caller);
    }
    return result;
}

static void patch_slot(IMAGE_THUNK_DATA *slot, void *replacement, void **original) {
    DWORD old = 0;
    if (!VirtualProtect(slot, sizeof(*slot), PAGE_READWRITE, &old))
        return;
    if (original != NULL && *original == NULL)
        *original = (void *)(uintptr_t)slot->u1.Function;
    slot->u1.Function = (uintptr_t)replacement;
    VirtualProtect(slot, sizeof(*slot), old, &old);
    FlushInstructionCache(GetCurrentProcess(), slot, sizeof(*slot));
}

static void hook_imports(HMODULE module) {
    IMAGE_DOS_HEADER *dos = (IMAGE_DOS_HEADER *)module;
    if (dos->e_magic != IMAGE_DOS_SIGNATURE)
        return;
    IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)((uint8_t *)module + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE)
        return;
    IMAGE_DATA_DIRECTORY directory = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if (directory.VirtualAddress == 0)
        return;
    IMAGE_IMPORT_DESCRIPTOR *descriptor = (IMAGE_IMPORT_DESCRIPTOR *)((uint8_t *)module + directory.VirtualAddress);
    for (; descriptor->Name != 0; descriptor++) {
        const char *dll = (const char *)module + descriptor->Name;
        if (_stricmp(dll, "WS2_32.dll") != 0)
            continue;
        IMAGE_THUNK_DATA *names = (IMAGE_THUNK_DATA *)((uint8_t *)module + descriptor->OriginalFirstThunk);
        IMAGE_THUNK_DATA *slots = (IMAGE_THUNK_DATA *)((uint8_t *)module + descriptor->FirstThunk);
        if (descriptor->OriginalFirstThunk == 0)
            continue;
        for (; names->u1.Function != 0; names++, slots++) {
            if (IMAGE_SNAP_BY_ORDINAL(names->u1.Ordinal))
                continue;
            IMAGE_IMPORT_BY_NAME *import = (IMAGE_IMPORT_BY_NAME *)((uint8_t *)module + names->u1.AddressOfData);
            if (strcmp((const char *)import->Name, "WSASendTo") == 0) {
                patch_slot(slots, (void *)hook_send_to, (void **)&g_send_to);
            } else if (strcmp((const char *)import->Name, "WSARecvFrom") == 0) {
                patch_slot(slots, (void *)hook_recv_from, (void **)&g_recv_from);
            }
        }
        break;
    }
}

static void open_log(void) {
    char path[MAX_PATH];
    DWORD length = GetModuleFileNameA(g_module, path, MAX_PATH);
    if (length == 0 || length >= MAX_PATH)
        return;
    char *slash = strrchr(path, '\\');
    if (slash == NULL)
        return;
    *slash = '\0';
    char name[MAX_PATH];
    const char *override = getenv("SPLITSEC_LOG");
    if (override != NULL && override[0] != '\0') {
        snprintf(name, sizeof(name), "%s", override);
    } else {
        /* A file per load: injected again into the same game, the log must
           not gain a second header in the middle. */
        snprintf(name, sizeof(name), "%s\\telemetry-%lu-%llu.bin", path, (unsigned long)GetCurrentProcessId(),
                 (unsigned long long)GetTickCount64());
    }
    g_file = CreateFileA(name, FILE_APPEND_DATA, FILE_SHARE_READ, NULL, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (g_file == INVALID_HANDLE_VALUE)
        return;
    LogHeader header;
    header.magic = LOG_MAGIC;
    header.version = LOG_VERSION;
    header.header_size = (uint16_t)sizeof(header);
    QueryPerformanceFrequency((LARGE_INTEGER *)&header.frequency);
    header.pid = GetCurrentProcessId();
    header.max_payload = MAX_PAYLOAD;
    header.image_base = g_image_base;
    FILETIME now;
    GetSystemTimePreciseAsFileTime(&now);
    QueryPerformanceCounter((LARGE_INTEGER *)&header.wall_qpc);
    header.wall_clock = ((uint64_t)now.dwHighDateTime << 32) | now.dwLowDateTime;
    DWORD written = 0;
    WriteFile(g_file, &header, sizeof(header), &written, NULL);
}

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved) {
    (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) {
        g_module = instance;
        DisableThreadLibraryCalls(instance);
        g_image_base = (uint32_t)(uintptr_t)GetModuleHandleA(NULL);
        open_log();
        hook_imports(GetModuleHandleA(NULL));
    } else if (reason == DLL_PROCESS_DETACH) {
        AcquireSRWLockExclusive(&g_lock);
        if (g_file != INVALID_HANDLE_VALUE)
            CloseHandle(g_file);
        g_file = INVALID_HANDLE_VALUE;
        ReleaseSRWLockExclusive(&g_lock);
    }
    return TRUE;
}
