/*
 * eject.exe <pid> [module]
 *
 * Unloads a DLL (default overlay.dll) from a running 32-bit process by
 * calling FreeLibrary in it, so a rebuilt overlay can be injected again
 * without restarting the game.
 */
#include <windows.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: eject.exe <pid> [module]\n");
        return 2;
    }
    DWORD pid = (DWORD)strtoul(argv[1], NULL, 10);
    const char *name = argc >= 3 ? argv[2] : "overlay.dll";

    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
    if (snap == INVALID_HANDLE_VALUE) {
        fprintf(stderr, "could not list modules of %lu: %lu\n", (unsigned long)pid,
                (unsigned long)GetLastError());
        return 1;
    }
    MODULEENTRY32 entry;
    entry.dwSize = sizeof entry;
    HMODULE base = NULL;
    for (BOOL more = Module32First(snap, &entry); more; more = Module32Next(snap, &entry))
        if (_stricmp(entry.szModule, name) == 0) base = entry.hModule;
    CloseHandle(snap);
    if (!base) {
        fprintf(stderr, "%s is not loaded in %lu\n", name, (unsigned long)pid);
        return 1;
    }

    HANDLE process = OpenProcess(PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION |
                                     PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ,
                                 FALSE, pid);
    if (!process) {
        fprintf(stderr, "OpenProcess failed: %lu\n", (unsigned long)GetLastError());
        return 1;
    }
    LPTHREAD_START_ROUTINE free_library =
        (LPTHREAD_START_ROUTINE)GetProcAddress(GetModuleHandleA("kernel32.dll"), "FreeLibrary");
    HANDLE thread = CreateRemoteThread(process, NULL, 0, free_library, base, 0, NULL);
    if (!thread) {
        fprintf(stderr, "CreateRemoteThread failed: %lu\n", (unsigned long)GetLastError());
        CloseHandle(process);
        return 1;
    }
    WaitForSingleObject(thread, 15000);
    DWORD freed = 0;
    GetExitCodeThread(thread, &freed);
    CloseHandle(thread);
    CloseHandle(process);
    printf("%s %s in pid %lu\n", name, freed ? "unloaded" : "NOT unloaded", (unsigned long)pid);
    return freed ? 0 : 1;
}
