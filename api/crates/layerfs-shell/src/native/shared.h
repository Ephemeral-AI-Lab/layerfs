#pragma once
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <shlobj.h>
#include <shobjidl.h>
#include <shlwapi.h>
#include <propkey.h>
#include <propsys.h>
#include <wrl/client.h>
#include <algorithm>
#include <array>
#include <set>
#include <new>
#include <cstdint>
#include <shellapi.h>
#include <cstring>
#include <cstdio>
#include <cwchar>
#include <string>
#include <string_view>
#include <memory>
#include <vector>

using Microsoft::WRL::ComPtr;
using std::wstring;
using std::wstring_view;
inline constexpr GUID kFolder = {
    0x18ddadf6, 0xd342, 0x4938, {0xa9, 0x41, 0xd1, 0x71, 0xf7, 0x91, 0x5d, 0x3b}};
inline constexpr wchar_t kPath[] = L"::{18DDADF6-D342-4938-A941-D171F7915D3B}";
struct Entry {
    wchar_t text[256]{};
    bool folder = false;
    uint64_t generation = 1;
};
// Match the ASCII sibling contract before interpreting a Shell edit as an operation.
// The controller is still responsible for authoritative validation and admission.
inline bool leaf(wstring_view v) {
    if (v.empty() || v.size() > 255 || v.back() == L'.' || v.back() == L' ' ||
        v.find_first_of(L"\\/:*?\"<>|") != v.npos)
        return false;
    for (auto c : v)
        if (c < 0x20 || c > 0x7e)
            return false;
    if (v.size() >= 4 && !_wcsnicmp(v.data(), L".NFS", 4)) {
        const auto tail = v.substr(4);
        const auto hex = [](wstring_view rest) {
            return std::all_of(rest.begin(), rest.end(), [](wchar_t c) {
                return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
            });
        };
        if ((tail.size() == 24 && hex(tail)) ||
            (tail.size() == 14 && tail[0] == L'.' && tail[9] == L'.' && hex(tail.substr(1, 8)) &&
             hex(tail.substr(10))))
            return false;
    }
    auto stem = v.substr(0, v.find(L'.'));
    while (!stem.empty() && stem.back() == L' ')
        stem.remove_suffix(1);
    const auto eq = [stem](wstring_view name) {
        return name.size() == stem.size() && !_wcsnicmp(name.data(), stem.data(), name.size());
    };
    if (eq(L"CON") || eq(L"NUL") || eq(L"PRN") || eq(L"AUX") || eq(L"CONIN$") || eq(L"CONOUT$"))
        return false;
    if (stem.size() == 4 && stem[3] >= L'0' && stem[3] <= L'9' &&
        (!_wcsnicmp(stem.data(), L"COM", 3) || !_wcsnicmp(stem.data(), L"LPT", 3)))
        return false;
    return true;
}

// Private command envelope between the view and its owning folder. It never
// carries controller credentials and is not a method on the public SDK.
struct __declspec(uuid("7A84E38B-84FE-42C0-89FD-56F45050366D")) IFolderEdit : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE Submit(HWND, PCUITEMID_CHILD, LPCWSTR, PITEMID_CHILD*) = 0;
};

// Private to the foreground host. DefView supplies its own F2 editor and
// calls SetNameOf synchronously. No credentials or attachment paths cross it.
struct __declspec(uuid("ED4BAB37-3589-4D41-BF37-EB4CF8C11E44")) IWindowsView : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE CreateDefault(IShellView**) = 0;
    virtual HRESULT STDMETHODCALLTYPE Ready() = 0;
    virtual HRESULT STDMETHODCALLTYPE Populate(IShellView*) = 0;
    virtual HRESULT STDMETHODCALLTYPE Accept(IShellView*, MSG*) = 0;
};

struct CaseOrder {
    bool operator()(const wstring& a, const wstring& b) const {
        return _wcsicmp(a.c_str(), b.c_str()) < 0;
    }
};
struct CatalogBuilder {
    std::vector<Entry> entries;
    std::set<wstring, CaseOrder> names;
    bool add(bool isFolder, wstring_view value) {
        if (!leaf(value) || !names.emplace(value).second)
            return false;
        Entry e;
        e.folder = isFolder;
        std::copy(value.begin(), value.end(), e.text);
        entries.push_back(e);
        return true;
    }
};

inline bool validId(wstring_view name) {
    if (name.size() != 38 || name[0] != L'{' || name[37] != L'}')
        return false;
    bool nonzero = false;
    for (size_t i = 1; i < 37; ++i) {
        if (i == 9 || i == 14 || i == 19 || i == 24) {
            if (name[i] != L'-')
                return false;
            continue;
        }
        if (!(name[i] >= L'0' && name[i] <= L'9') && !(name[i] >= L'A' && name[i] <= L'F'))
            return false;
        nonzero |= name[i] != L'0';
    }
    return nonzero;
}

inline bool copyId(wstring_view text, wchar_t (&out)[39]) {
    if (!validId(text))
        return false;
    std::copy(text.begin(), text.end(), out);
    out[38] = 0;
    return true;
}

inline bool stageId(wstring_view path, wchar_t (&out)[39]) {
    // A controller creates the marker in a private folder on a local drive.
    // Do not resolve a UNC path, a shell command or a device supplied as a marker.
    if (path.size() >= MAX_PATH || path.size() < 4 || path[1] != L':' || path[2] != L'\\' ||
        !((path[0] >= L'A' && path[0] <= L'Z') || (path[0] >= L'a' && path[0] <= L'z')))
        return false;
    for (size_t i = 3; i < path.size();) {
        auto end = path.find(L'\\', i);
        auto segment = path.substr(i, end - i);
        if (segment.empty() || segment.back() == L'.' || segment.back() == L' ' ||
            segment.find_first_of(L"<>:\"/|?*") != path.npos)
            return false;
        for (wchar_t ch : segment)
            if (ch < 32)
                return false;
        if (end == path.npos)
            break;
        i = end + 1;
    }
    auto slash = path.rfind(L'\\');
    if (slash < 3)
        return false;
    auto tail = path.substr(slash + 1);
    if (!tail.starts_with(L"LayerFS.") || tail.substr(8) != wstring_view(kPath + 2))
        return false;
    auto parent = path.substr(0, slash);
    auto name = parent.substr(parent.rfind(L'\\') + 1);
    return name.starts_with(L"LayerFS-") && copyId(name.substr(8), out);
}

struct Handle {
    HANDLE value = nullptr;
    Handle() = default;
    explicit Handle(HANDLE h) : value(h) {}
    Handle(const Handle&) = delete;
    Handle& operator=(const Handle&) = delete;
    ~Handle() { reset(); }
    explicit operator bool() const { return value && value != INVALID_HANDLE_VALUE; }
    void reset(HANDLE h = nullptr) {
        if (*this)
            CloseHandle(value);
        value = h;
    }
};
