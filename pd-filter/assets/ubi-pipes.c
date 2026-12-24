/* Runs in a Ubisoft game's Wine prefix (see ../src/ubisoft_play.rs). It opens the named pipes the Ubisoft launcher has, passes every connection's bytes to Zest over a local
 * TCP connection, starts the game, and ends when the game has ended. It knows nothing of the messages. Build: ./build-ubi-pipes.sh
 * Arguments: <the game's program> <its folder> [its arguments]. Environment: ZEST_UBI_PORT, ZEST_UBI_KEY (32 characters, sent first on each TCP connection). */
#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0600
#include <winsock2.h>
#include <windows.h>
#include <shellapi.h>

static const wchar_t *NAMES[] = { L"game_start_ipc_pipe_", L"uplay_api_process_ipc_pipe_", L"uplay_ipc_pipe_", L"uplay_aux_ipc_pipe_", L"uplay_service_ipc_pipe_", L"orbit_ipc_pipe_",
    L"uplay_protocol_ipc_pipe_", L"uplay_overlay_ipc_pipe_", L"uplay_crash_reporter_ipc_pipe_" };
#define COUNT 9
#define API_PROCESS 1
static char key[33]; static unsigned short port; static HANDLE started; static DWORD session;
static HANDLE games[64]; static LONG game_count;

struct link { HANDLE pipe; SOCKET sock; int kind; };

static BOOL pipe_io(HANDLE p, BOOL write, char *b, DWORD n, DWORD *did) {
    OVERLAPPED o = {0}; o.hEvent = CreateEventW(0, TRUE, FALSE, 0);
    BOOL ok = write ? WriteFile(p, b, n, 0, &o) : ReadFile(p, b, n, 0, &o);
    if (ok || GetLastError() == ERROR_IO_PENDING) ok = GetOverlappedResult(p, &o, did, TRUE);
    CloseHandle(o.hEvent); return ok;
}
/* Zest's answers to the game */
static DWORD WINAPI down(void *a) {
    struct link *l = a; char b[16384]; int n;
    while ((n = recv(l->sock, b, sizeof b, 0)) > 0) {
        for (DWORD at = 0, did; at < (DWORD)n; at += did) if (!pipe_io(l->pipe, TRUE, b + at, n - at, &did) || !did) goto end;
        if (l->kind == API_PROCESS) SetEvent(started);   /* the game has been welcomed: its starter may go */
    }
end: CancelIoEx(l->pipe, 0); return 0;
}
static DWORD WINAPI serve(void *a) {
    struct link *l = a; char b[16384]; DWORD n; ULONG pid = 0; struct sockaddr_in to = {0};
    GetNamedPipeClientProcessId(l->pipe, &pid);
    if (l->kind == API_PROCESS && pid) { HANDLE h = OpenProcess(SYNCHRONIZE, FALSE, pid); if (h) { LONG i = InterlockedIncrement(&game_count) - 1; if (i < 64) games[i] = h; } }
    l->sock = socket(AF_INET, SOCK_STREAM, 0); to.sin_family = AF_INET; to.sin_port = htons(port); to.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (!connect(l->sock, (struct sockaddr *)&to, sizeof to)) {
        char head[37]; memcpy(head, key, 32); head[32] = (char)l->kind; memcpy(head + 33, &pid, 4);
        send(l->sock, head, 37, 0);
        HANDLE t = CreateThread(0, 0, down, l, 0, 0);
        while (pipe_io(l->pipe, FALSE, b, sizeof b, &n) && n) { DWORD at = 0; while (at < n) { int s = send(l->sock, b + at, n - at, 0); if (s <= 0) break; at += s; } if (at < n) break; }
        shutdown(l->sock, SD_BOTH); WaitForSingleObject(t, 5000); CloseHandle(t);
    }
    closesocket(l->sock); DisconnectNamedPipe(l->pipe); CloseHandle(l->pipe); HeapFree(GetProcessHeap(), 0, l); return 0;
}
static HANDLE make(int kind) {
    wchar_t name[128]; wsprintfW(name, L"\\\\.\\pipe\\terminal_%u_%s", session, NAMES[kind]);
    return CreateNamedPipeW(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, PIPE_UNLIMITED_INSTANCES, 65536, 65536, 0, 0);
}
static HANDLE first[COUNT];
static DWORD WINAPI listen_on(void *a) {
    int kind = (int)(INT_PTR)a; HANDLE p = first[kind];
    while (p != INVALID_HANDLE_VALUE) {
        OVERLAPPED o = {0}; o.hEvent = CreateEventW(0, TRUE, FALSE, 0); DWORD n;
        BOOL ok = ConnectNamedPipe(p, &o);
        if (!ok) { DWORD e = GetLastError(); ok = e == ERROR_PIPE_CONNECTED || (e == ERROR_IO_PENDING && GetOverlappedResult(p, &o, &n, TRUE)); }
        CloseHandle(o.hEvent);
        HANDLE next = make(kind);
        struct link *l = ok ? HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, sizeof *l) : 0;
        if (l) { l->pipe = p; l->kind = kind; HANDLE t = CreateThread(0, 0, serve, l, 0, 0); if (t) CloseHandle(t); } else CloseHandle(p);
        p = next;
    }
    return 0;
}
static BOOL game_runs(void) { LONG n = game_count; for (LONG i = 0; i < n && i < 64; i++) if (games[i] && WaitForSingleObject(games[i], 0) == WAIT_TIMEOUT) return TRUE; return FALSE; }

int WINAPI wWinMain(HINSTANCE a, HINSTANCE b, LPWSTR c, int d) {
    (void)a; (void)b; (void)c; (void)d;
    int argc; wchar_t **argv = CommandLineToArgvW(GetCommandLineW(), &argc); WSADATA w; char t[16] = {0};
    if (argc < 3 || GetEnvironmentVariableA("ZEST_UBI_KEY", key, sizeof key) != 32 || !GetEnvironmentVariableA("ZEST_UBI_PORT", t, sizeof t) || WSAStartup(MAKEWORD(2, 2), &w)) return 90;
    for (char *p = t; *p; p++) port = port * 10 + (*p - '0');
    /* the game need not know them */
    SetEnvironmentVariableA("ZEST_UBI_KEY", 0); SetEnvironmentVariableA("ZEST_UBI_PORT", 0);
    ProcessIdToSessionId(GetCurrentProcessId(), &session);
    for (int i = 0; i < COUNT; i++) { first[i] = make(i); if (first[i] == INVALID_HANDLE_VALUE) return 91; CloseHandle(CreateThread(0, 0, listen_on, (void *)(INT_PTR)i, 0, 0)); }
    SECURITY_ATTRIBUTES inherit = { sizeof inherit, 0, TRUE }; started = CreateEventW(&inherit, FALSE, FALSE, 0);
    static wchar_t line[32768]; lstrcatW(line, L"\""); lstrcatW(line, argv[1]); lstrcatW(line, L"\""); if (argc > 3) { lstrcatW(line, L" "); lstrcatW(line, argv[3]); }
    STARTUPINFOW si = {0}; si.cb = sizeof si; PROCESS_INFORMATION pi;
    if (!CreateProcessW(argv[1], line, 0, 0, TRUE, 0, 0, argv[2], &si, &pi)) return 92;
    WaitForSingleObject(pi.hProcess, INFINITE);
    /* the first program only asks the starter to start the real one; a game may also start itself again */
    for (int idle = 0; idle < 30; idle++) { if (game_runs()) idle = 0; Sleep(500); }
    DWORD code = 0; GetExitCodeProcess(pi.hProcess, &code); ExitProcess(code);
}
