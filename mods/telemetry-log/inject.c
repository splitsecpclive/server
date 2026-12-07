/*
 * inject.exe
 *
 * Starts a 32-bit game suspended, loads telemetry-log.dll into it, then
 * resumes it. Kept separate from the DLL so the game install is not modified:
 * run the game through this launcher when a log is wanted.
 *
 *   inject.exe "C:\...\SplitSecond.exe" [telemetry-log.dll] [game arguments...]
 *
 * Both programs must be 32-bit, because the game is.
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static void resolve(const char *input, char *output, DWORD size) {
    if (GetFullPathNameA(input, size, output, NULL) == 0)
        snprintf(output, size, "%s", input);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: inject.exe <game.exe> [dll] [game args...]\n");
        return 2;
    }

    char exe[MAX_PATH];
    char dll[MAX_PATH];
    char command[32768];
    resolve(argv[1], exe, MAX_PATH);
    resolve(argc >= 3 ? argv[2] : "telemetry-log.dll", dll, MAX_PATH);

    snprintf(command, sizeof(command), "\"%s\"", exe);
    for (int index = 3; index < argc; index++) {
        size_t used = strlen(command);
        snprintf(command + used, sizeof(command) - used, " %s", argv[index]);
    }

    char directory[MAX_PATH];
    snprintf(directory, sizeof(directory), "%s", exe);
    char *slash = strrchr(directory, '\\');
    if (slash != NULL)
        *slash = '\0';

    STARTUPINFOA startup;
    PROCESS_INFORMATION process;
    memset(&startup, 0, sizeof(startup));
    startup.cb = sizeof(startup);
    if (!CreateProcessA(exe, command, NULL, NULL, FALSE, CREATE_SUSPENDED, NULL, directory, &startup, &process)) {
        fprintf(stderr, "CreateProcess failed: %lu\n", (unsigned long)GetLastError());
        return 1;
    }

    size_t size = strlen(dll) + 1;
    void *remote = VirtualAllocEx(process.hProcess, NULL, size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if (remote == NULL || !WriteProcessMemory(process.hProcess, remote, dll, size, NULL)) {
        fprintf(stderr, "could not write the DLL path: %lu\n", (unsigned long)GetLastError());
        TerminateProcess(process.hProcess, 1);
        return 1;
    }

    HMODULE kernel = GetModuleHandleA("kernel32.dll");
    LPTHREAD_START_ROUTINE load_library = (LPTHREAD_START_ROUTINE)GetProcAddress(kernel, "LoadLibraryA");
    HANDLE thread = CreateRemoteThread(process.hProcess, NULL, 0, load_library, remote, 0, NULL);
    if (thread == NULL) {
        fprintf(stderr, "CreateRemoteThread failed: %lu\n", (unsigned long)GetLastError());
        TerminateProcess(process.hProcess, 1);
        return 1;
    }

    WaitForSingleObject(thread, 15000);
    DWORD loaded = 0;
    GetExitCodeThread(thread, &loaded);
    CloseHandle(thread);
    VirtualFreeEx(process.hProcess, remote, 0, MEM_RELEASE);

    if (loaded == 0) {
        fprintf(stderr, "the game did not load the DLL (LoadLibrary returned 0)\n");
        TerminateProcess(process.hProcess, 1);
        return 1;
    }

    printf("loaded %s into pid %lu; log written next to the DLL\n", dll, (unsigned long)process.dwProcessId);
    ResumeThread(process.hThread);
    CloseHandle(process.hThread);
    CloseHandle(process.hProcess);
    return 0;
}
