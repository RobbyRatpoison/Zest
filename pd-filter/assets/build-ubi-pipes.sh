#!/bin/sh
# Builds ubi-pipes.exe from ubi-pipes.c (needs mingw-w64). The result is committed, so building Zest does not need it.
cd "$(dirname "$0")" && x86_64-w64-mingw32-gcc -Os -s -Wall -Wextra -municode -mwindows -Wl,--no-insert-timestamp -o ubi-pipes.exe ubi-pipes.c -lws2_32 -lshell32
