#pragma once
#include "shared.h"

// An empty marker lives in the controller's private local directory. No
// filesystem calls on a view-provided UNC name and no reparse redirection.
inline bool localMarker(LPCWSTR marker) {
    wchar_t drive[] = {marker[0], L':', L'\\', 0};
    wchar_t local[MAX_PATH]{};
    if (GetDriveTypeW(drive) != DRIVE_FIXED || wcscpy_s(local, marker))
        return false;
    for (;;) {
        DWORD flags = GetFileAttributesW(local);
        if (flags == INVALID_FILE_ATTRIBUTES || !(flags & FILE_ATTRIBUTE_DIRECTORY) ||
            (flags & FILE_ATTRIBUTE_REPARSE_POINT))
            return false;
        if (PathIsRootW(local))
            return true;
        if (!PathRemoveFileSpecW(local))
            return false;
    }
}

inline bool adjacentDLL(wchar_t (&path)[MAX_PATH]) {
    DWORD n = GetModuleFileNameW(nullptr, path, MAX_PATH);
    return n && n < MAX_PATH && PathRemoveFileSpecW(path) && PathAppendW(path, L"LayerFSView.dll");
}

inline bool companionLoaded() {
    HMODULE module = GetModuleHandleW(L"LayerFSView.dll");
    wchar_t parent[MAX_PATH]{}, loaded[MAX_PATH]{};
    DWORD n = module ? GetModuleFileNameW(module, loaded, MAX_PATH) : 0;
    return n && n < MAX_PATH && adjacentDLL(parent) && !_wcsicmp(loaded, parent);
}
