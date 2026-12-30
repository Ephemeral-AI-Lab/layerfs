// LayerFS in-process Shell folder. No process launch, credentials or file mutation here.
#include "client.h"
#include <propvarutil.h>
#include <atomic>
namespace {
LONG live = 0;
LONG locks = 0;
struct Counted {
    LONG refs = 1;
    Counted() { InterlockedIncrement(&live); }
    ~Counted() { InterlockedDecrement(&live); }
};
#define COUNTED_REFS                                                                               \
    ULONG STDMETHODCALLTYPE AddRef() override {                                                    \
        return InterlockedIncrement(&refs);                                                        \
    }                                                                                              \
    ULONG STDMETHODCALLTYPE Release() override {                                                   \
        const auto n = InterlockedDecrement(&refs);                                                \
        if (!n)                                                                                    \
            delete this;                                                                           \
        return n;                                                                                  \
    }
bool sameID(PCUIDLIST_RELATIVE a, PCUIDLIST_RELATIVE b) {
    return a && b && ILGetSize(a) == ILGetSize(b) && !memcmp(a, b, ILGetSize(a));
}
struct Catalog {
    bool armed = false, consumed = false, touched = false;
    HRESULT outcome = E_PENDING;
    PCUITEMID_CHILD from = nullptr;
    wchar_t dest[256]{};
    std::vector<Entry> entries;
    Client change;
    bool attached = false;
    // A name can later move to a different row. Each successful publication
    // has a view-wide generation so that old IDs can never select that row.
    uint64_t generation = 1;
    GUID domain{};
    bool busy = false, unsure = false;

    SRWLOCK lock = SRWLOCK_INIT;
};
struct Guard {
    Catalog& listing;
    explicit Guard(Catalog& source) : listing(source) { AcquireSRWLockExclusive(&listing.lock); }
    ~Guard() { ReleaseSRWLockExclusive(&listing.lock); }
};

struct Id : Entry {
    GUID domain{};
    bool unmarshal(PCUITEMID_CHILD p, const Catalog& owner) {
        if (!p)
            return false;
        const auto src = reinterpret_cast<const BYTE*>(p);
        USHORT cb = 0;
        memcpy(&cb, src, 2);
        if (cb < 31 || cb > 285 || memcmp(src + 2, "LF4", 3) != 0 || src[5] > 1)
            return false;
        memcpy(&domain, src + 6, 16);
        if (domain == GUID_NULL || domain != owner.domain)
            return false;
        memcpy(&generation, src + 22, 8);
        if (!generation)
            return false;
        folder = src[5] != 0;
        for (size_t i = 30; i < cb; ++i) {
            if (src[i] < 32 || src[i] > 126)
                return false;
            text[i - 30] = src[i];
        }
        text[cb - 30] = 0;
        return leaf(text);
    }
    bool find(LPCWSTR name, Catalog& listing) {
        domain = listing.domain;
        Guard held(listing);
        for (auto& x : listing.entries) {
            if (!wcscmp(name, x.text)) {
                static_cast<Entry&>(*this) = x;
                return true;
            }
        }
        return false;
    }
    bool current(Catalog& listing) const {
        Id row;
        return row.find(text, listing) && row.domain == domain && row.generation == generation &&
               row.folder == folder;
    }
    PITEMID_CHILD marshal() const {
        auto len = wcslen(text);
        if (!leaf(text))
            return nullptr;
        const auto cb = static_cast<USHORT>(len + 30);
        auto p = static_cast<BYTE*>(CoTaskMemAlloc(cb + 2));
        if (!p)
            return nullptr;
        memcpy(p, &cb, 2);
        memcpy(p + 2, "LF4", 3);
        memcpy(p + 6, &domain, 16);
        p[5] = folder ? 1 : 0;
        memcpy(p + 22, &generation, 8);
        for (size_t i = 0; i < len; ++i)
            p[i + 30] = static_cast<BYTE>(text[i]);
        p[cb] = p[cb + 1] = 0;
        return reinterpret_cast<PITEMID_CHILD>(p);
    }
};
HRESULT answer(STRRET* value, LPCWSTR s) {
    if (!value)
        return E_POINTER;
    value->uType = STRRET_WSTR;
    return SHStrDupW(s, &value->pOleStr);
}
struct Props final : IPropertyStore, Counted {
    COUNTED_REFS
    Id item;
    explicit Props(const Id& info) : item(info) {}
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (riid != IID_IUnknown && riid != IID_IPropertyStore)
            return E_NOINTERFACE;
        *out = static_cast<IPropertyStore*>(this);
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetCount(DWORD* count) override {
        if (!count)
            return E_POINTER;
        *count = 3;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetAt(DWORD n, PROPERTYKEY* result) override {
        if (!result)
            return E_POINTER;
        if (n > 2)
            return E_INVALIDARG;
        *result = n == 2 ? PKEY_FileName : n ? PKEY_SFGAOFlags : PKEY_ItemNameDisplay;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetValue(REFPROPERTYKEY key, PROPVARIANT* out) override {
        if (!out)
            return E_POINTER;
        PropVariantInit(out);

        if (IsEqualPropertyKey(key, PKEY_FileName) || IsEqualPropertyKey(key, PKEY_ItemNameDisplay))
            return InitPropVariantFromString(item.text, out);
        if (IsEqualPropertyKey(key, PKEY_SFGAOFlags))
            return InitPropVariantFromUInt32(SFGAO_CANRENAME | (item.folder ? SFGAO_FOLDER : 0),
                                             out);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetValue(REFPROPERTYKEY, REFPROPVARIANT) override {
        return STG_E_ACCESSDENIED;
    }
    HRESULT STDMETHODCALLTYPE Commit() override { return S_OK; }
};
struct Listing final : IEnumIDList, Counted {
    COUNTED_REFS
    std::vector<Id> items;
    size_t pos = 0;
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (riid != IID_IUnknown && riid != IID_IEnumIDList)
            return E_NOINTERFACE;
        *out = static_cast<IEnumIDList*>(this);
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Next(ULONG n, PITEMID_CHILD* list, ULONG* actual) override {
        if (actual)
            *actual = 0;
        if (!n)
            return S_OK;
        if (!list || (!actual && n != 1))
            return E_INVALIDARG;
        *list = nullptr;
        ULONG total = static_cast<ULONG>(std::min<size_t>(n, items.size() - pos));
        for (ULONG i = 0; i < total; ++i) {
            list[i] = items[pos + i].marshal();
            if (!list[i]) {
                for (ULONG j = 0; j < i; ++j) {
                    CoTaskMemFree(list[j]);
                    list[j] = nullptr;
                }
                return E_OUTOFMEMORY;
            }
        }
        pos += total;
        if (actual)
            *actual = total;
        return n == total ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Skip(ULONG n) override {
        const auto total = std::min<size_t>(n, items.size() - pos);
        pos += total;
        return n == total ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Reset() override {
        pos = 0;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Clone(IEnumIDList** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        auto copy = new (std::nothrow) Listing;
        if (!copy)
            return E_OUTOFMEMORY;
        try {
            copy->items = items;
            copy->pos = pos;
        } catch (...) {
            copy->Release();
            return E_OUTOFMEMORY;
        }
        *out = copy;
        return S_OK;
    }
};
#include "medium.h"
#include "operation.h"
#include "view.h"
#include "defview.h"
struct Directory final : IShellFolder2,
                         IPersistFolder2,
                         IItemNameLimits,
                         IFolderEdit,
                         IWindowsView,
                         IShellFolderViewCB,
                         Counted {
    Catalog listing;
    COUNTED_REFS
    PIDLIST_ABSOLUTE here = nullptr;
    wchar_t marker[39]{};
    bool linked = false;
    bool populated = false;
    std::atomic<bool> enumerated{false};
    DWORD uiThread = 0;
    DefaultView system;
    ~Directory() { CoTaskMemFree(here); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id == IID_IPersistFolder2 || id == IID_IPersistFolder || id == IID_IPersist)
            *out = static_cast<IPersistFolder2*>(this);
        else if (id == IID_IUnknown || id == IID_IShellFolder || id == IID_IShellFolder2)
            *out = static_cast<IShellFolder2*>(this);
        else if (id == IID_IShellFolderViewCB)
            *out = static_cast<IShellFolderViewCB*>(this);
        else if (id == __uuidof(IWindowsView))
            *out = static_cast<IWindowsView*>(this);
        else if (id == __uuidof(IFolderEdit))
            *out = static_cast<IFolderEdit*>(this);
        else if (id == IID_IItemNameLimits)
            *out = static_cast<IItemNameLimits*>(this);
        else
            return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetClassID(CLSID* out) override {
        if (!out)
            return E_POINTER;
        *out = kFolder;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Initialize(PCIDLIST_ABSOLUTE p) override {
        if (!p || here)
            return E_INVALIDARG;
        // Directory enumeration must not connect. Defer opening the one-use
        // controller until the Shell asks for a view of this precise marker.
        wchar_t path[MAX_PATH]{};
        if (!SHGetPathFromIDListW(p, path) || !stageId(path, marker))
            return E_INVALIDARG;
        here = ILCloneFull(p);
        if (!here)
            return E_OUTOFMEMORY;

        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetCurFolder(PIDLIST_ABSOLUTE* out) override {
        if (!out)
            return E_POINTER;
        *out = here ? ILCloneFull(here) : nullptr;
        return !here ? S_FALSE : *out ? S_OK : E_OUTOFMEMORY;
    }
    HRESULT STDMETHODCALLTYPE GetValidCharacters(PWSTR* valid, PWSTR* invalid) override {
        if (!valid || !invalid)
            return E_POINTER;
        *valid = nullptr;
        return SHStrDupW(L"<>:\"/\\|?*", invalid);
    }
    HRESULT STDMETHODCALLTYPE GetMaxLength(LPCWSTR, int* out) override {
        if (!out)
            return E_POINTER;
        *out = 255;
        return S_OK;
    }
    SFGAOF flags(bool isFolder) {
        Guard held(listing);
        return ((!listing.unsure && !listing.busy && listing.attached) ? SFGAO_CANRENAME : 0) |
               (isFolder ? SFGAO_FOLDER : 0);
    }
    HRESULT STDMETHODCALLTYPE ParseDisplayName(HWND, IBindCtx*, LPWSTR text, ULONG* used,
                                               PIDLIST_RELATIVE* out, ULONG* attrs) override {

        if (used)
            *used = 0;
        if (!out)
            return E_POINTER;
        *out = nullptr;
        Id x;
        if (!text || !x.find(text, listing))
            return HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND);
        *out = x.marshal();
        if (!*out)
            return E_OUTOFMEMORY;
        if (attrs)
            *attrs &= flags(x.folder);
        if (used)
            *used = static_cast<ULONG>(wcslen(x.text));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE EnumObjects(HWND, SHCONTF opts, IEnumIDList** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        auto e = new (std::nothrow) Listing;
        if (!e)
            return E_OUTOFMEMORY;
        try {
            Guard held(listing);
            for (const auto& y : listing.entries) {
                if (opts & (y.folder ? SHCONTF_FOLDERS : SHCONTF_NONFOLDERS)) {
                    Id x;
                    x.domain = listing.domain;
                    static_cast<Entry&>(x) = y;
                    e->items.push_back(x);
                }
            }
        } catch (...) {
            e->Release();
            return E_OUTOFMEMORY;
        }
        if (e->items.empty()) {
            e->Release();
            return S_FALSE;
        }
        *out = e;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE BindToObject(PCUIDLIST_RELATIVE child, IBindCtx*, REFIID iid,
                                           void** out) override {
        if (iid == IID_ITransferMediumItem) {
            if (!out)
                return E_POINTER;
            *out = nullptr;
            Id x;
            if (!here || !x.unmarshal(child, listing) || !ILIsEmpty(ILNext(child)))
                return E_INVALIDARG;
            auto medium = new (std::nothrow) Medium(&listing, this, here, child);
            if (!medium)
                return E_OUTOFMEMORY;
            if (!medium->home || !medium->expected) {
                medium->Release();
                return E_OUTOFMEMORY;
            }
            *out = static_cast<ITransferMediumItem*>(medium);
            return S_OK;
        }
        if (iid == IID_IPropertyStore) {
            if (!out)
                return E_POINTER;
            *out = nullptr;
            Id x;
            if (!x.unmarshal(child, listing))
                return E_INVALIDARG;
            *out = static_cast<IPropertyStore*>(new (std::nothrow) Props(x));
            return *out ? S_OK : E_OUTOFMEMORY;
        }

        if (out)
            *out = nullptr;
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE BindToStorage(PCUIDLIST_RELATIVE, IBindCtx*, REFIID,
                                            void** out) override {
        if (out)
            *out = nullptr;
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE CompareIDs(LPARAM, PCUIDLIST_RELATIVE a,
                                         PCUIDLIST_RELATIVE b) override {
        Id x, y;
        if (!a || !b || !x.unmarshal(a, listing) || !y.unmarshal(b, listing) ||
            !ILIsEmpty(ILNext(a)) || !ILIsEmpty(ILNext(b)))
            return E_INVALIDARG;
        int cmp = wcscmp(x.text, y.text);
        if (!cmp && x.generation != y.generation)
            cmp = x.generation < y.generation ? -1 : 1;
        if (!cmp && x.folder != y.folder)
            cmp = x.folder ? -1 : 1;
        return MAKE_HRESULT(SEVERITY_SUCCESS, 0, static_cast<USHORT>((cmp > 0) - (cmp < 0)));
    }
    HRESULT connectView() {
        if (!here || linked)
            return E_ACCESSDENIED;
        linked = true;
        try {
            CatalogBuilder rows;
            GUID domain{};
            if (FAILED(CoCreateGuid(&domain)) || !listing.change.attach(marker, rows))
                return E_ACCESSDENIED;
            Guard held(listing);
            listing.entries.swap(rows.entries);
            listing.domain = domain;
            listing.attached = true;
        } catch (...) {
            return E_OUTOFMEMORY;
        }
        return S_OK;
    }
    // The private host chooses the view before attaching. Never switch modes
    // after a failed activation or bind a second client to this directory.
    HRESULT STDMETHODCALLTYPE CreateDefault(IShellView** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (auto hr = connectView(); hr != S_OK)
            return hr;
        uiThread = GetCurrentThreadId();
        SFV_CREATE spec{};
        spec.cbSize = sizeof(spec);
        spec.pshf = this;
        spec.psfvcb = this;
        return SHCreateShellFolderView(&spec, out);
    }

    HRESULT STDMETHODCALLTYPE MessageSFVCB(UINT msg, WPARAM, LPARAM) override {
        if (msg != SFVM_BACKGROUNDENUMDONE)
            return E_NOTIMPL;
        enumerated = true;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Ready() override {
        Guard guard(listing);
        if (listing.unsure)
            return E_ABORT;
        return enumerated ? S_OK : S_FALSE;
    }

    void STDMETHODCALLTYPE Detach() override {
        if (uiThread != GetCurrentThreadId())
            return;
        system.frame = nullptr;
        system.rows.Reset();
    }

    bool bound(IShellView* view, ComPtr<IFolderView2>& rows) {
        ComPtr<IShellFolder> source;
        return uiThread == GetCurrentThreadId() && view &&
               SUCCEEDED(view->QueryInterface(IID_PPV_ARGS(&rows))) && rows &&
               SUCCEEDED(rows->GetFolder(IID_PPV_ARGS(&source))) &&
               source.Get() == static_cast<IShellFolder*>(this);
    }

    HRESULT STDMETHODCALLTYPE Populate(IShellView* view) override {
        ComPtr<IFolderView2> rows;
        ComPtr<IShellFolderView> list;
        int count = -1;
        if (!bound(view, rows) || !enumerated || populated ||
            FAILED(view->QueryInterface(IID_PPV_ARGS(&list))) || !list ||
            rows->ItemCount(SVGIO_ALLVIEW, &count) != S_OK || count ||
            FAILED(rows->SetRedraw(FALSE)))
            return E_FAIL;
        // The local marker is empty. Supply exactly the controller's children
        // to this view, independently of filesystem-path enumeration.
        size_t added = 0;
        for (const auto& entry : listing.entries) {
            Id id;
            id.domain = listing.domain;
            static_cast<Entry&>(id) = entry;
            Child child(id.marshal());
            UINT index = UINT_MAX;
            if (!child || list->AddObject(child.get(), &index) != S_OK)
                break;
            child.release();
            ++added;
        }
        if (FAILED(rows->SetRedraw(TRUE)) || added != listing.entries.size() ||
            rows->ItemCount(SVGIO_ALLVIEW, &count) != S_OK || count < 0 ||
            static_cast<size_t>(count) != added)
            return E_FAIL;
        int selected = -1;
        if (rows->ItemCount(SVGIO_SELECTION, &selected) != S_OK || selected)
            return E_ABORT;
        HWND frame = nullptr;
        if (view->GetWindow(&frame) != S_OK || !frame || !GetParent(frame))
            return E_ABORT;
        system.frame = frame;
        system.rows = rows;
        populated = true;
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE CreateViewObject(HWND, REFIID riid, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (riid != IID_IShellView)
            return E_NOINTERFACE;
        if (auto hr = connectView(); hr != S_OK)
            return hr;
        auto view = new (std::nothrow) NativeView(this, listing);
        if (!view)
            return E_OUTOFMEMORY;
        *out = static_cast<IShellView*>(view);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetAttributesOf(UINT n, PCUITEMID_CHILD_ARRAY items,
                                              SFGAOF* mask) override {

        if (!mask)
            return E_POINTER;
        if (!n) {
            *mask &= SFGAO_FOLDER | SFGAO_HASSUBFOLDER | SFGAO_BROWSABLE;
            return S_OK;
        }
        if (!items)
            return E_INVALIDARG;
        for (UINT i = 0; i < n; ++i) {
            Id x;
            if (!x.unmarshal(items[i], listing) || !ILIsEmpty(ILNext(items[i])))
                return E_INVALIDARG;
            *mask &= flags(x.folder);
            if ((*mask & SFGAO_CANRENAME) && !x.current(listing))
                *mask &= ~SFGAO_CANRENAME;
        }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetUIObjectOf(HWND, UINT count, PCUITEMID_CHILD_ARRAY kids, REFIID id,
                                            UINT*, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id == IID_IDataObject && here && count == 1 && kids) {
            if (uiThread) {
                Guard guard(listing);
                if (uiThread != GetCurrentThreadId() || !listing.armed ||
                    !sameID(listing.from, kids[0]))
                    return E_NOINTERFACE;
            }
            Id target;
            if (!target.unmarshal(kids[0], listing) || !ILIsEmpty(ILNext(kids[0])) ||
                !target.current(listing))
                return E_INVALIDARG;
            return SHCreateDataObject(here, count, kids, nullptr, id, out);
        }

        if (id == IID_IItemNameLimits)
            return QueryInterface(id, out);
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE GetDisplayNameOf(PCUITEMID_CHILD child, SHGDNF flagsIn,
                                               STRRET* value) override {

        if (!child || ILIsEmpty(child))
            return answer(value, (flagsIn & SHGDN_FORPARSING) ? kPath : L"LayerFS");
        Id x;
        if (!x.unmarshal(child, listing))
            return E_INVALIDARG;
        if ((flagsIn & SHGDN_FORPARSING) && !(flagsIn & SHGDN_INFOLDER)) {
            wchar_t result[320]{};
            if (swprintf_s(result, L"%s\\%s", kPath, x.text) <= 0)
                return E_INVALIDARG;
            return answer(value, result);
        }
        return answer(value, x.text);
    }
    HRESULT STDMETHODCALLTYPE Submit(HWND hwnd, PCUITEMID_CHILD child, LPCWSTR dest,
                                     PITEMID_CHILD* changed) override {
        if (!changed)
            return E_POINTER;
        *changed = nullptr;
        if (uiThread)
            return E_ACCESSDENIED;
        return transfer(hwnd, child, dest, changed);
    }
    HRESULT transfer(HWND hwnd, PCUITEMID_CHILD child, LPCWSTR dest, PITEMID_CHILD* changed) {
        Id selected;
        if (!here || !child || !selected.unmarshal(child, listing) || !ILIsEmpty(ILNext(child)) ||
            !dest || !leaf(dest) || !_wcsicmp(selected.text, dest) || !selected.current(listing))
            return E_INVALIDARG;
        {
            Guard guard(listing);
            if (!listing.attached || listing.unsure || listing.busy || listing.armed)
                return E_ACCESSDENIED;
            listing.armed = true;
            listing.consumed = false;
            listing.touched = false;
            listing.outcome = E_PENDING;
            listing.from = child;
            wcscpy_s(listing.dest, dest);
        }
        auto hr = operate(hwnd, here, this, child, dest, changed, listing);
        {
            Guard guard(listing);
            listing.armed = false;
            listing.from = nullptr;
            listing.dest[0] = 0;
            const bool accepted = listing.touched && listing.consumed && listing.outcome == S_OK;
            if (hr == S_OK && accepted && *changed) {
                return S_OK;
            }
            CoTaskMemFree(*changed);
            *changed = nullptr;
            if (hr == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS) && listing.outcome == hr &&
                listing.touched) {
                return hr;
            }
            listing.unsure = true;
            listing.change.unconfirmed();
            return E_ABORT;
        }
    }
    HRESULT STDMETHODCALLTYPE SetNameOf(HWND sender, PCUITEMID_CHILD item, LPCWSTR name,
                                        SHGDNF caller, PITEMID_CHILD* out) override {
        if (out)
            *out = nullptr;

        if (sender) {
            // The Shell supplies the completed name. A separate inner call
            // without a window consumes the one permitted transfer below.
            if (!out || uiThread != GetCurrentThreadId() || caller != SHGDN_INFOLDER ||
                system.changing)
                return E_ABORT;
            system.changing = true;
            auto original = system.selected(sender, item);
            auto hr = original ? transfer(sender, original.get(), name, out) : E_ABORT;
            if (hr == S_OK && !system.publish(original.get(), *out)) {
                CoTaskMemFree(*out);
                *out = nullptr;
                Guard guard(listing);
                listing.unsure = true;
                listing.change.unconfirmed();
                hr = E_ABORT;
            }
            system.changing = false;
            return hr;
        }
        Id from, to;
        if (!from.unmarshal(item, listing) || !name || !leaf(name) || !_wcsicmp(name, from.text))
            return E_INVALIDARG;
        to.domain = from.domain;
        to.folder = from.folder;
        wcscpy_s(to.text, name);

        size_t index = 0;
        PITEMID_CHILD changed = nullptr;
        {
            Guard held(listing);
            if (!listing.attached || listing.unsure || listing.busy || !listing.armed ||
                !listing.consumed || listing.touched || !sameID(listing.from, item) ||
                wcscmp(listing.dest, name))
                return E_ACCESSDENIED;
            listing.touched = true;
            for (; index < listing.entries.size(); ++index) {
                const auto& y = listing.entries[index];
                if (y.generation == from.generation && y.folder == from.folder &&
                    !wcscmp(y.text, from.text))
                    break;
            }
            if (index >= listing.entries.size() || listing.generation == UINT64_MAX)
                return E_ACCESSDENIED;
            to.generation = listing.generation + 1;
            changed = out ? to.marshal() : nullptr;
            if (out && !changed)
                return E_OUTOFMEMORY;
            listing.busy = true;
        }
        HRESULT hr = listing.change.submit(from.text, to.text);
        if (hr != S_OK) {
            CoTaskMemFree(changed);
            Guard held(listing);
            listing.busy = false;
            listing.outcome = hr;
            listing.unsure = hr != HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS);
            return FAILED(hr) ? hr : E_FAIL;
        }
        {
            Guard held(listing);
            listing.busy = false;
            listing.outcome = hr;
            listing.generation = to.generation;
            listing.entries[index] = static_cast<const Entry&>(to);
        }
        if (out)
            *out = changed;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDefaultSearchGUID(GUID*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE EnumSearches(IEnumExtraSearch** out) override {
        if (out)
            *out = nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE GetDefaultColumn(DWORD, ULONG* sort, ULONG* show) override {
        if (sort)
            *sort = 0;
        if (show)
            *show = 0;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDefaultColumnState(UINT idx, SHCOLSTATEF* attrs) override {
        if (!attrs)
            return E_POINTER;
        if (idx)
            return E_INVALIDARG;
        *attrs = static_cast<SHCOLSTATEF>(SHCOLSTATE_TYPE_STR | SHCOLSTATE_ONBYDEFAULT);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDetailsEx(PCUITEMID_CHILD child, const SHCOLUMNID* key,
                                           VARIANT* v) override {
        if (!key || !v)
            return E_POINTER;
        VariantInit(v);
        if (!IsEqualPropertyKey(*key, PKEY_ItemNameDisplay))
            return E_NOTIMPL;
        Id x;
        if (!x.unmarshal(child, listing))
            return E_INVALIDARG;
        v->bstrVal = SysAllocString(x.text);
        if (!v->bstrVal)
            return E_OUTOFMEMORY;
        v->vt = VT_BSTR;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDetailsOf(PCUITEMID_CHILD child, UINT idx,
                                           SHELLDETAILS* d) override {
        if (!d)
            return E_POINTER;
        if (idx)
            return E_INVALIDARG;
        d->fmt = LVCFMT_LEFT;
        d->cxChar = 32;
        if (!child)
            return answer(&d->str, L"Name");
        return GetDisplayNameOf(child, SHGDN_INFOLDER, &d->str);
    }
    HRESULT STDMETHODCALLTYPE MapColumnToSCID(UINT idx, SHCOLUMNID* key) override {
        if (!key)
            return E_POINTER;
        if (idx)
            return E_INVALIDARG;
        *key = PKEY_ItemNameDisplay;
        return S_OK;
    }
};
struct Factory final : IClassFactory, Counted {
    COUNTED_REFS
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (riid != IID_IUnknown && riid != IID_IClassFactory)
            return E_NOINTERFACE;
        *out = static_cast<IClassFactory*>(this);
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE CreateInstance(IUnknown* outer, REFIID riid, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (outer)
            return CLASS_E_NOAGGREGATION;
        auto obj = new (std::nothrow) Directory;
        if (!obj)
            return E_OUTOFMEMORY;
        HRESULT hr = obj->QueryInterface(riid, out);
        obj->Release();
        return hr;
    }
    HRESULT STDMETHODCALLTYPE LockServer(BOOL b) override {
        if (b)
            InterlockedIncrement(&locks);
        else
            InterlockedDecrement(&locks);
        return S_OK;
    }
};
} // namespace
extern "C" HRESULT WINAPI DllGetClassObject(REFCLSID cls, REFIID riid, void** out) {
    if (!out)
        return E_POINTER;
    *out = nullptr;
    if (cls != kFolder)
        return CLASS_E_CLASSNOTAVAILABLE;
    auto obj = new (std::nothrow) Factory;
    if (!obj)
        return E_OUTOFMEMORY;
    HRESULT hr = obj->QueryInterface(riid, out);
    obj->Release();
    return hr;
}
extern "C" HRESULT WINAPI DllCanUnloadNow() {
    return !InterlockedCompareExchange(&live, 0, 0) && !InterlockedCompareExchange(&locks, 0, 0)
               ? S_OK
               : S_FALSE;
}
