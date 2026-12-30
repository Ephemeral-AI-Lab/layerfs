// The system Shell opens one verified PIDL. Only a registered marker
// has a broker that can confirm activation and handle edits.
#include "channel.h"
#include "unc.h"
#include <fcntl.h>
#include <io.h>

namespace {
int admit(DWORD shell, bool unc) {
    bridge::Session session;
    if (!shell || !session.init() || !session.session)
        return 11;
    return unc || route::registered() ? 0 : 12;
}

int openInExplorer(LPCWSTR path, bool unc) {
    const auto shell = desktop::shell();
    if (int error = admit(shell, unc))
        return error;
    auto target = unc ? route::unc::bind(path) : route::bind(path);
    if (!target)
        return 13;
    if (shell != desktop::shell() || (!unc && !route::registered()))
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
        return admit(desktop::shell(), false);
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
    wchar_t path[MAX_PATH]{}, id[39]{};
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, input, -1, path, MAX_PATH) ||
        std::fgetc(stdin) != EOF || std::ferror(stdin))
        return 10;
    const bool unc = route::unc::root(path);
    if (!unc && !stageId(path, id))
        return 10;
    if (FAILED(OleInitialize(nullptr)))
        return 16;
    int code = 17;
    try {
        code = openInExplorer(path, unc);
    } catch (...) {
    }
    OleUninitialize();
    return code;
}
