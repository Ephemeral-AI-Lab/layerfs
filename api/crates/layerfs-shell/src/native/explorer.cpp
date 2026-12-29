// Foreground only. The system Shell opens one verified PIDL. The owner
// separately waits for its view in Explorer before admitting any edit.
#include "channel.h"
#include "explorer.h"
#include <fcntl.h>
#include <io.h>

namespace {
int admit(DWORD shell) {
    bridge::Session session;
    if (!shell || !session.init() || !session.session)
        return 11;
    return route::registered() ? 0 : 12;
}

int openInExplorer(LPCWSTR marker) {
    const auto shell = desktop::shell();
    if (int error = admit(shell))
        return error;
    auto target = route::bind(marker);
    if (!target)
        return 13;
    if (shell != desktop::shell() || !route::registered())
        return 14;
    SHELLEXECUTEINFOW se{};
    se.cbSize = sizeof(se);
    se.fMask = SEE_MASK_IDLIST | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC;
    se.lpVerb = L"open";
    se.lpIDList = target.get();
    se.nShow = SW_SHOWNORMAL;
    return ShellExecuteExW(&se) ? 0 : 15;
}
} // namespace

int wmain(int argc, wchar_t** argv) {
    if (argc == 2 && wstring_view(argv[1]) == L"--check")
        return admit(desktop::shell());
    if (argc != 2 || wstring_view(argv[1]) != L"--open" ||
        GetFileType(GetStdHandle(STD_INPUT_HANDLE)) != FILE_TYPE_PIPE ||
        _setmode(_fileno(stdin), _O_BINARY) == -1)
        return 64;
    char input[4 * MAX_PATH]{};
    size_t n = 0;
    for (;;) {
        int c = std::fgetc(stdin);
        if (c == '\n')
            break;
        if (c < 32 || n + 1 >= sizeof(input))
            return 10;
        input[n++] = static_cast<char>(c);
    }
    wchar_t marker[MAX_PATH]{}, id[39]{};
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, input, -1, marker, MAX_PATH) ||
        !stageId(marker, id) || std::fgetc(stdin) != EOF || std::ferror(stdin))
        return 10;
    if (FAILED(OleInitialize(nullptr)))
        return 16;
    int code = 17;
    try {
        code = openInExplorer(marker);
    } catch (...) {
    }
    OleUninitialize();
    return code;
}
