#include "host.h"
#include <fcntl.h>
#include <io.h>
int serve(bool explorer);
namespace {
int display(bool useDefault) {
    if (GetFileType(GetStdHandle(STD_INPUT_HANDLE)) != FILE_TYPE_PIPE ||
        _setmode(_fileno(stdin), _O_BINARY) == -1)
        return 64;
    char data[4 * MAX_PATH]{};
    size_t used = 0;
    for (;;) {
        int c = std::fgetc(stdin);
        if (c == '\n')
            break;
        if (c < 32 || used + 1 >= std::size(data))
            return 10;
        data[used++] = static_cast<char>(c);
    }
    wchar_t path[MAX_PATH]{};
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, data, -1, path, MAX_PATH))
        return 10;
    Host window;
    auto code = window.open(path, useDefault);
    if (code)
        return code;
    if (GetFileType(GetStdHandle(STD_OUTPUT_HANDLE)) == FILE_TYPE_PIPE) {
        if (_setmode(_fileno(stdout), _O_BINARY) == -1 || std::fputs("opened\n", stdout) == EOF ||
            std::fflush(stdout))
            return 26;
    }
    return window.loop(GetStdHandle(STD_INPUT_HANDLE));
}
} // namespace
int wmain(int argc, wchar_t** argv) {
    if (argc != 2)
        return 64;
    const bool explorer = wstring_view(argv[1]) == L"--serve-explorer";
    if (explorer || wstring_view(argv[1]) == L"--serve") {
        try {
            return serve(explorer);
        } catch (...) {
            return 76;
        }
    }
    const bool useDefault = wstring_view(argv[1]) == L"--defview";
    if (!useDefault && wstring_view(argv[1]) != L"--view")
        return 64;
    if (FAILED(OleInitialize(nullptr)))
        return 27;
    int code = 28;
    try {
        code = display(useDefault);
    } catch (...) {
        code = 28;
    }
    OleUninitialize();
    return code;
}
