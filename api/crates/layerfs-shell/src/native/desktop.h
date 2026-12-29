#pragma once
#include "shared.h"

// Only the existing desktop Shell in the caller's session. Never switch
// sessions, start another desktop, inspect unrelated windows or borrow a token.
namespace desktop {
inline DWORD shell() {
    DWORD session = 0, owner = 0, other = 0;
    HWND window = GetShellWindow();
    if (!window || !ProcessIdToSessionId(GetCurrentProcessId(), &session) || !session ||
        !GetWindowThreadProcessId(window, &owner) || !owner ||
        !ProcessIdToSessionId(owner, &other) || session != other)
        return 0;
    return owner;
}

inline bool inExplorer() {
    wchar_t windows[MAX_PATH]{}, actual[MAX_PATH]{};
    UINT dir = GetSystemWindowsDirectoryW(windows, MAX_PATH);
    DWORD n = GetModuleFileNameW(nullptr, actual, MAX_PATH);
    return GetCurrentProcessId() == shell() && n && n < MAX_PATH && dir && dir < MAX_PATH &&
           PathAppendW(windows, L"explorer.exe") && !_wcsicmp(windows, actual);
}

inline bool cabinet(HWND frame) {
    if (!frame || !inExplorer())
        return false;
    HWND root = GetAncestor(frame, GA_ROOT);
    DWORD owner = 0;
    wchar_t name[64]{};
    return root && IsChild(root, frame) && GetWindowThreadProcessId(root, &owner) &&
           owner == GetCurrentProcessId() && GetClassNameW(root, name, 64) &&
           !wcscmp(name, L"CabinetWClass");
}
} // namespace desktop
