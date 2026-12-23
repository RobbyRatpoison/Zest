/* The stand-in for EA's launcher in a game's own Wine prefix (see pd-filter/src/sources/ea_play.rs). As Origin.exe it only stays open: EA's games look for a running
 * program at the launcher's registered path. Under any other name it ends at once with success: it takes the place of a game's DirectX installer while EA's setup runs
 * (Proton brings its own DirectX, and that installer fails there with a window that waits for a click).
 * i686-w64-mingw32-gcc -Os -s -nostdlib -ffreestanding -fno-asynchronous-unwind-tables -Wl,--entry,_start,--subsystem,windows -o ../../pd-filter/assets/ea-stub.exe stub.c -lkernel32 */
#include <windows.h>
void start(void) {
    char p[MAX_PATH + 1];
    DWORD n = GetModuleFileNameA(NULL, p, MAX_PATH);
    const char *w = "origin.exe"; int i = 0;
    if (n > 10) for (; i < 10; i++) { char c = p[n - 10 + i]; if (c >= 'A' && c <= 'Z') c += 32; if (c != w[i]) break; }
    if (i == 10) for (;;) Sleep(INFINITE);
    ExitProcess(0);
}
