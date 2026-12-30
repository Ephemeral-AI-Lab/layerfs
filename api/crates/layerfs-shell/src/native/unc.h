#pragma once
#include "explorer.h"
#include <wrl/implements.h>

// Only the controller can supply the exact private root of a live UNC offer.
// This checks its spelling, not its ownership. Never take a path from a view.
namespace route::unc {
inline bool root(wstring_view path) {
    constexpr wstring_view prefix = LR"(\\127.0.)";
    if (!path.starts_with(prefix))
        return false;
    path.remove_prefix(prefix.size());
    // WindowsNfsEndpoint::unc_host reserves 127.0.0.x for drive mounts.
    for (wchar_t delimiter : {L'.', L'\\'}) {
        auto n = path.find(delimiter);
        if (n == 0 || n > 3 || path.front() == L'0')
            return false;
        unsigned octet = 0;
        for (wchar_t ch : path.substr(0, n)) {
            if (ch < L'0' || ch > L'9')
                return false;
            octet = octet * 10 + (ch - L'0');
        }
        if (octet > 254)
            return false;
        path.remove_prefix(n + 1);
    }
    constexpr wstring_view parent = L"layerfs\\";
    if (path.starts_with(parent))
        path.remove_prefix(parent.size());
    return path.size() == 32 && std::all_of(path.begin(), path.end(), [](wchar_t ch) {
        return (ch >= L'0' && ch <= L'9') || (ch >= L'a' && ch <= L'f');
    });
}

namespace wrl = Microsoft::WRL;
class DirectoryData final
    : public wrl::RuntimeClass<wrl::RuntimeClassFlags<wrl::ClassicCom>, IFileSystemBindData> {
    WIN32_FIND_DATAW data{};

  public:
    HRESULT STDMETHODCALLTYPE SetFindData(const WIN32_FIND_DATAW* record) override {
        if (!record)
            return E_POINTER;
        data = *record;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetFindData(WIN32_FIND_DATAW* record) override {
        if (!record)
            return E_POINTER;
        *record = data;
        return S_OK;
    }
};

inline bool same(PCIDLIST_ABSOLUTE id, wstring_view path) {
    wchar_t actual[MAX_PATH]{};
    return id && SHGetPathFromIDListW(id, actual) && path == actual;
}

// The NFS redirector can open a directory that the Shell cannot resolve
// through network resource discovery. Give the parser the directory type
// from that exact path. Searching for a share in its parent is unreliable.
inline Absolute bind(LPCWSTR path) {
    if (!path || !root(path))
        return {};
    WIN32_FIND_DATAW data{};
    data.dwFileAttributes = GetFileAttributesW(path);
    if (data.dwFileAttributes == INVALID_FILE_ATTRIBUTES ||
        !(data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
        (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) ||
        wcscpy_s(data.cFileName, wcsrchr(path, L'\\') + 1))
        return {};

    auto directory = wrl::Make<DirectoryData>();
    ComPtr<IBindCtx> context;
    wchar_t key[] = STR_FILE_SYS_BIND_DATA;
    if (!directory || directory->SetFindData(&data) != S_OK ||
        CreateBindCtx(0, &context) != S_OK || !context ||
        context->RegisterObjectParam(key, directory.Get()) != S_OK)
        return {};

    PIDLIST_ABSOLUTE parsed = nullptr;
    auto hr = SHParseDisplayName(path, context.Get(), &parsed, 0, nullptr);
    Absolute target(parsed);
    if (hr != S_OK || !same(parsed, path))
        return {};

    // Rebind without the context, exactly as the next consumer must.
    ComPtr<IShellItem> item;
    ComPtr<IShellFolder> folder;
    ComPtr<IPersistFolder2> persist;
    CLSID cls{};
    if (SHCreateItemFromIDList(parsed, IID_PPV_ARGS(&item)) != S_OK || !item ||
        item->BindToHandler(nullptr, BHID_SFObject, IID_PPV_ARGS(&folder)) != S_OK || !folder ||
        folder.As(&persist) != S_OK || !persist || persist->GetClassID(&cls) != S_OK ||
        cls != CLSID_ShellFSFolder)
        return {};
    PIDLIST_ABSOLUTE bound = nullptr;
    hr = persist->GetCurFolder(&bound);
    Absolute current(bound);
    if (hr != S_OK || !same(bound, path))
        return {};
    return target;
}
} // namespace route::unc
