/* A tiny WSASendTo/WSARecvFrom client used to smoke-test the logging DLL. */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <stdio.h>
#include <string.h>

#pragma comment(lib, "ws2_32.lib")

int main(void) {
    WSADATA data;
    if (WSAStartup(MAKEWORD(2, 2), &data) != 0)
        return 1;

    SOCKET receiver = WSASocketA(AF_INET, SOCK_DGRAM, 0, NULL, 0, 0);
    struct sockaddr_in address;
    memset(&address, 0, sizeof(address));
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    address.sin_port = 0;
    if (bind(receiver, (struct sockaddr *)&address, sizeof(address)) != 0)
        return 1;
    int length = sizeof(address);
    if (getsockname(receiver, (struct sockaddr *)&address, &length) != 0)
        return 1;

    SOCKET sender = WSASocketA(AF_INET, SOCK_DGRAM, 0, NULL, 0, 0);
    const char *messages[] = {"telemetry test 1", "telemetry test 2", "telemetry test 3"};
    for (int index = 0; index < 3; index++) {
        WSABUF buffer;
        buffer.buf = (char *)messages[index];
        buffer.len = (ULONG)strlen(messages[index]);
        DWORD sent = 0;
        if (WSASendTo(sender, &buffer, 1, &sent, 0, (struct sockaddr *)&address, sizeof(address), NULL, NULL) != 0) {
            fprintf(stderr, "WSASendTo failed: %d\n", WSAGetLastError());
            return 1;
        }
        printf("sent %lu bytes\n", (unsigned long)sent);
    }

    char incoming[256];
    WSABUF buffer;
    buffer.buf = incoming;
    buffer.len = sizeof(incoming);
    DWORD received = 0;
    DWORD flags = 0;
    struct sockaddr_in from;
    int from_length = sizeof(from);
    if (WSARecvFrom(receiver, &buffer, 1, &received, &flags, (struct sockaddr *)&from, &from_length, NULL, NULL) != 0) {
        fprintf(stderr, "WSARecvFrom failed: %d\n", WSAGetLastError());
        return 1;
    }
    printf("received %lu bytes\n", (unsigned long)received);

    closesocket(sender);
    closesocket(receiver);
    WSACleanup();
    return 0;
}
