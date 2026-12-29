#pragma once
#include "marker.h"

// This path has no private COM mapping. Require both the user's registration
// and the effective registration to name our exact adjacent DLL. Registration
// and installation are outside the controller's authority.
namespace route {
inline bool matches(HKEY root, LPCWSTR base, LPCWSTR path) {
    wchar_t prefix[128]{}, key[160]{};
    if (swprintf_s(prefix, L"%s\\%s", base, kPath + 2) <= 0 ||
        swprintf_s(key, L"%s\\InprocServer32", prefix) <= 0)
        return false;
    auto string = [&](LPCWSTR name, LPCWSTR expected) {
        wchar_t actual[MAX_PATH]{};
        DWORD bytes = sizeof(actual);
        return RegGetValueW(root, key, name, RRF_RT_REG_SZ | RRF_NOEXPAND, nullptr, actual,
                            &bytes) == ERROR_SUCCESS &&
               bytes == (wcslen(expected) + 1) * sizeof(wchar_t) && !_wcsicmp(actual, expected);
    };
    if (!string(nullptr, path) || !string(L"ThreadingModel", L"Apartment") ||
        swprintf_s(key, L"%s\\ShellFolder", prefix) <= 0)
        return false;
    DWORD value = 0, bytes = sizeof(value);
    return RegGetValueW(root, key, L"Attributes", RRF_RT_REG_DWORD, nullptr, &value, &bytes) ==
               ERROR_SUCCESS &&
           bytes == sizeof(value) && value == (SFGAO_FOLDER | SFGAO_HASSUBFOLDER | SFGAO_BROWSABLE);
}
inline bool registered() {
    wchar_t dll[MAX_PATH]{};
    if (!adjacentDLL(dll))
        return false;
    auto attributes = GetFileAttributesW(dll);
    return attributes != INVALID_FILE_ATTRIBUTES &&
           !(attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) &&
           matches(HKEY_CURRENT_USER, L"Software\\Classes\\CLSID", dll) &&
           matches(HKEY_CLASSES_ROOT, L"CLSID", dll);
}

struct FreeId {
    void operator()(PIDLIST_ABSOLUTE p) const { CoTaskMemFree(p); }
};
using Absolute = std::unique_ptr<std::remove_pointer_t<PIDLIST_ABSOLUTE>, FreeId>;

inline bool bound(IShellFolder* folder, PCIDLIST_ABSOLUTE pidl) {
    ComPtr<IPersistFolder2> persist;
    CLSID id{};
    PIDLIST_ABSOLUTE p = nullptr;
    if (!folder || !pidl || folder->QueryInterface(IID_PPV_ARGS(&persist)) != S_OK || !persist ||
        persist->GetClassID(&id) != S_OK || id != kFolder || !companionLoaded())
        return false;
    auto hr = persist->GetCurFolder(&p);
    Absolute current(p);
    return hr == S_OK && p && ILGetSize(p) == ILGetSize(pidl) && !memcmp(p, pidl, ILGetSize(p));
}

inline Absolute bind(LPCWSTR marker) {
    wchar_t id[39]{};
    if (!marker || !stageId(marker, id) || !localMarker(marker) || !PathIsDirectoryEmptyW(marker))
        return {};
    PIDLIST_ABSOLUTE p = nullptr;
    auto hr = SHParseDisplayName(marker, nullptr, &p, 0, nullptr);
    Absolute target(p);
    if (hr != S_OK || !p)
        return {};
    ComPtr<IShellFolder> parent, folder;
    PCUITEMID_CHILD item = nullptr;
    if (SHBindToParent(p, IID_PPV_ARGS(&parent), &item) != S_OK || !parent || !item ||
        parent->BindToObject(item, nullptr, IID_PPV_ARGS(&folder)) != S_OK ||
        !bound(folder.Get(), p))
        return {};
    return target;
}
} // namespace route
