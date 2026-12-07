/*
 * inject_pid.exe
 *
 * Loads a DLL into an already running 32-bit process, so the game does not have
 * to be restarted (and a race in progress is not interrupted).
 *
 *   inject_pid.exe <pid> [dll]
 *
 * Must be 32-bit, like the game: the remote thread starts at the 32-bit
 * LoadLibraryA, whose address a 64-bit process cannot use this way.
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: inject_pid.exe <pid> [dll]\n");
        return 2;
    }
    DWORD pid = (DWORD)strtoul(argv[1], NULL, 10);
    const char *input = argc >= 3 ? argv[2] : "telemetry-log.dll";
    char dll[MAX_PATH];
    if (GetFullPathNameA(input, MAX_PATH, dll, NULL) == 0) {
        fprintf(stderr, "could not resolve %s: %lu\n", input, (unsigned long)GetLastError());
        return 1;
    }

    HANDLE process = OpenProcess(PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION |
                                     PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ,
                                 FALSE, pid);
    if (process == NULL) {
        fprintf(stderr, "OpenProcess(%lu) failed: %lu\n", (unsigned long)pid,
                (unsigned long)GetLastError());
        return 1;
    }

    size_t size = strlen(dll) + 1;
    void *remote = VirtualAllocEx(process, NULL, size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if (remote == NULL || !WriteProcessMemory(process, remote, dll, size, NULL)) {
        fprintf(stderr, "could not write the DLL path: %lu\n", (unsigned long)GetLastError());
        CloseHandle(process);
        return 1;
    }

    HMODULE kernel = GetModuleHandleA("kernel32.dll");
    LPTHREAD_START_ROUTINE load_library =
        (LPTHREAD_START_ROUTINE)GetProcAddress(kernel, "LoadLibraryA");
    HANDLE thread = CreateRemoteThread(process, NULL, 0, load_library, remote, 0, NULL);
    if (thread == NULL) {
        fprintf(stderr, "CreateRemoteThread failed: %lu\n", (unsigned long)GetLastError());
        VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        CloseHandle(process);
        return 1;
    }

    WaitForSingleObject(thread, 15000);
    DWORD loaded = 0;
    GetExitCodeThread(thread, &loaded);
    CloseHandle(thread);
    VirtualFreeEx(process, remote, 0, MEM_RELEASE);
    CloseHandle(process);

    if (loaded == 0) {
        fprintf(stderr, "LoadLibrary returned 0\n");
        return 1;
    }
    printf("loaded %s into pid %lu (module base 0x%lx)\n", dll, (unsigned long)pid,
           (unsigned long)loaded);
    return 0;
}
