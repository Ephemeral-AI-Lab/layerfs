// Shell transfer for one selected virtual item. Only RenameItem can reach the owner.
struct Medium final : ITransferMediumItem,
                      IShellItem2,
                      IParentAndItem,
                      IPersistIDList,
                      ITransferSource,
                      Counted {
    COUNTED_REFS
    Catalog* listing;
    ComPtr<IShellFolder> folder;
    PIDLIST_ABSOLUTE home = nullptr;
    PITEMID_CHILD expected = nullptr;
    ComPtr<ITransferAdviseSink> sink;
    bool attempted = false, isParent = false;
    Medium(Catalog* cat, IShellFolder* f, PCIDLIST_ABSOLUTE h, PCUITEMID_CHILD item)
        : listing(cat), folder(f), home(ILCloneFull(h)), expected(ILCloneChild(item)) {}
    ~Medium() {
        CoTaskMemFree(home);
        CoTaskMemFree(expected);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id == IID_IUnknown || id == IID_ITransferMediumItem || id == IID_IRelatedItem)
            *out = static_cast<ITransferMediumItem*>(this);
        else if (id == IID_IShellItem || id == IID_IShellItem2)
            *out = static_cast<IShellItem2*>(this);
        else if (id == IID_IParentAndItem)
            *out = static_cast<IParentAndItem*>(this);
        else if (id == IID_IPersist || id == IID_IPersistIDList)
            *out = static_cast<IPersistIDList*>(this);
        else if (id == IID_ITransferSource) {
            *out = static_cast<ITransferSource*>(this);
        } else
            return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetItemIDList(PIDLIST_ABSOLUTE* out) override {
        return GetIDList(out);
    }
    HRESULT STDMETHODCALLTYPE GetItem(IShellItem** out) override {

        return QueryInterface(IID_IShellItem, reinterpret_cast<void**>(out));
    }
    HRESULT STDMETHODCALLTYPE GetClassID(CLSID* out) override {
        if (!out)
            return E_POINTER;
        *out = kFolder;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetIDList(PCIDLIST_ABSOLUTE) override { return E_ACCESSDENIED; }
    HRESULT STDMETHODCALLTYPE GetIDList(PIDLIST_ABSOLUTE* out) override {
        if (!out)
            return E_POINTER;

        *out = isParent ? ILCloneFull(home) : ILCombine(home, expected);
        return *out ? S_OK : E_OUTOFMEMORY;
    }
    HRESULT STDMETHODCALLTYPE BindToHandler(IBindCtx*, REFGUID kind, REFIID riid,
                                            void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (kind == BHID_Transfer && riid == IID_ITransferSource)
            return QueryInterface(riid, out);
        if (kind == BHID_SFObject) {
            if (isParent)
                return folder->QueryInterface(riid, out);
            return folder->BindToObject(expected, nullptr, riid, out);
        }
        if (isParent && kind == BHID_SFViewObject)
            return folder->CreateViewObject(nullptr, riid, out);
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE GetParent(IShellItem** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;

        if (!isParent) {
            auto dir = new (std::nothrow) Medium(listing, folder.Get(), home, expected);
            if (!dir)
                return E_OUTOFMEMORY;
            if (!dir->home || !dir->expected) {
                dir->Release();
                return E_OUTOFMEMORY;
            }
            dir->isParent = true;
            *out = static_cast<IShellItem*>(dir);
            return S_OK;
        }
        return MK_E_NOOBJECT;
    }
    HRESULT STDMETHODCALLTYPE GetDisplayName(SIGDN kind, PWSTR* text) override {

        if (!text)
            return E_POINTER;
        *text = nullptr;
        if (isParent)
            return SHGetNameFromIDList(home, kind, text);
        if (kind == SIGDN_FILESYSPATH || kind == SIGDN_URL)
            return E_FAIL;
        STRRET name{};
        auto hr = folder->GetDisplayNameOf(expected, static_cast<SHGDNF>(kind & 0xffff), &name);
        if (FAILED(hr))
            return hr;
        return StrRetToStrW(&name, expected, text);
    }
    HRESULT STDMETHODCALLTYPE GetAttributes(SFGAOF mask, SFGAOF* attrs) override {
        if (!attrs)
            return E_POINTER;

        if (isParent)
            *attrs = mask & (SFGAO_FOLDER | SFGAO_BROWSABLE);
        else {
            *attrs = mask;
            PCUITEMID_CHILD target = expected;
            auto hr = folder->GetAttributesOf(1, &target, attrs);
            if (FAILED(hr))
                return hr;
        }
        return *attrs == mask ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Compare(IShellItem* other, SICHINTF, int* order) override {
        if (!other || !order)
            return E_POINTER;
        PIDLIST_ABSOLUTE pos = nullptr;
        auto hr = SHGetIDListFromObject(other, &pos);
        if (FAILED(hr) || !pos)
            return E_INVALIDARG;
        PIDLIST_ABSOLUTE own = nullptr;
        if (FAILED(GetIDList(&own))) {
            CoTaskMemFree(pos);
            return E_FAIL;
        }
        auto n = ILGetSize(pos), m = ILGetSize(own);
        auto cmp = memcmp(own, pos, std::min(n, m));
        CoTaskMemFree(own);
        *order = cmp ? (cmp < 0 ? -1 : 1) : (m > n) - (m < n);
        CoTaskMemFree(pos);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetPropertyStore(GETPROPERTYSTOREFLAGS a0, REFIID a1,
                                               void** a2) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetPropertyStore(a0, a1, a2);
    }
    HRESULT STDMETHODCALLTYPE GetPropertyStoreWithCreateObject(GETPROPERTYSTOREFLAGS a0,
                                                               IUnknown* a1, REFIID a2,
                                                               void** a3) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetPropertyStoreWithCreateObject(a0, a1, a2, a3);
    }
    HRESULT STDMETHODCALLTYPE GetPropertyStoreForKeys(const PROPERTYKEY* a0, UINT a1,
                                                      GETPROPERTYSTOREFLAGS a2, REFIID a3,
                                                      void** a4) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetPropertyStoreForKeys(a0, a1, a2, a3, a4);
    }
    HRESULT STDMETHODCALLTYPE GetPropertyDescriptionList(REFPROPERTYKEY a0, REFIID a1,
                                                         void** a2) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetPropertyDescriptionList(a0, a1, a2);
    }
    HRESULT STDMETHODCALLTYPE Update(IBindCtx* a0) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->Update(a0);
    }
    HRESULT STDMETHODCALLTYPE GetProperty(REFPROPERTYKEY a0, PROPVARIANT* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetProperty(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetCLSID(REFPROPERTYKEY a0, CLSID* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetCLSID(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetFileTime(REFPROPERTYKEY a0, FILETIME* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetFileTime(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetInt32(REFPROPERTYKEY a0, int* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetInt32(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetString(REFPROPERTYKEY a0, LPWSTR* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetString(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetUInt32(REFPROPERTYKEY a0, ULONG* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetUInt32(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetUInt64(REFPROPERTYKEY a0, ULONGLONG* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetUInt64(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE GetBool(REFPROPERTYKEY a0, BOOL* a1) override {

        ComPtr<IShellItem2> bridge;
        HRESULT hr = SHCreateItemWithParent(home, folder.Get(), expected, IID_PPV_ARGS(&bridge));
        return FAILED(hr) ? hr : bridge->GetBool(a0, a1);
    }
    HRESULT STDMETHODCALLTYPE SetParentAndItem(PCIDLIST_ABSOLUTE, IShellFolder*,
                                               PCUITEMID_CHILD) override {
        return E_ACCESSDENIED;
    }
    HRESULT STDMETHODCALLTYPE GetParentAndItem(PIDLIST_ABSOLUTE* parent, IShellFolder** obj,
                                               PITEMID_CHILD* child) override {

        if (parent)
            *parent = nullptr;
        if (obj)
            *obj = nullptr;
        if (child)
            *child = nullptr;
        if (isParent)
            return E_UNEXPECTED;
        auto base = parent ? ILCloneFull(home) : nullptr;
        auto what = child ? ILCloneChild(expected) : nullptr;
        if ((parent && !base) || (child && !what)) {
            CoTaskMemFree(base);
            CoTaskMemFree(what);
            return E_OUTOFMEMORY;
        }
        if (parent)
            *parent = base;
        if (child)
            *child = what;
        if (obj) {
            *obj = folder.Get();
            (*obj)->AddRef();
        }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Advise(ITransferAdviseSink* s, DWORD* cookie) override {
        if (!cookie || !s)
            return E_POINTER;
        *cookie = 0;
        if (sink)
            return E_UNEXPECTED;
        sink = s;
        *cookie = 1;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Unadvise(DWORD cookie) override {
        if (cookie != 1 || !sink)
            return E_INVALIDARG;
        sink.Reset();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetProperties(IPropertyChangeArray*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE OpenItem(IShellItem*, TRANSFER_SOURCE_FLAGS, REFIID,
                                       void** out) override {
        if (out)
            *out = nullptr;
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE MoveItem(IShellItem*, IShellItem*, LPCWSTR, TRANSFER_SOURCE_FLAGS,
                                       IShellItem** out) override {
        if (out)
            *out = nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE RecycleItem(IShellItem*, IShellItem*, TRANSFER_SOURCE_FLAGS,
                                          IShellItem** out) override {
        if (out)
            *out = nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE RemoveItem(IShellItem*, TRANSFER_SOURCE_FLAGS) override {
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE RenameItem(IShellItem* old, LPCWSTR next, TRANSFER_SOURCE_FLAGS flags,
                                         IShellItem** out) override {

        if (!out || !old || !next)
            return E_POINTER;
        *out = nullptr;
        if (attempted || !leaf(next) ||
            (flags & (TSF_RENAME_EXIST | TSF_OVERWRITE_EXIST | TSF_MOVE_AS_COPY_DELETE)))
            return E_ACCESSDENIED;
        PIDLIST_ABSOLUTE object = nullptr;
        HRESULT hr = SHGetIDListFromObject(old, &object);
        auto wanted = ILCombine(home, expected);
        bool exact = SUCCEEDED(hr) && wanted && object && ILGetSize(object) == ILGetSize(wanted) &&
                     !memcmp(wanted, object, ILGetSize(object));
        CoTaskMemFree(wanted);
        CoTaskMemFree(object);
        if (!exact)
            return E_ACCESSDENIED;
        attempted = true;
        {
            Guard guard(*listing);
            if (!listing->armed || listing->consumed || listing->unsure ||
                !sameID(expected, listing->from) || wcscmp(next, listing->dest))
                return E_ACCESSDENIED;
            listing->consumed = true;
        }
        PITEMID_CHILD changed = nullptr;
        hr = folder->SetNameOf(nullptr, expected, next, SHGDN_INFOLDER, &changed);
        // Shell queues its own collision resolution for ERROR_ALREADY_EXISTS.
        // Stop the Shell job here. The caller keeps the owner's exact result.
        if (hr != S_OK || !changed) {
            CoTaskMemFree(changed);
            return E_ABORT;
        }
        hr = SHCreateItemWithParent(home, folder.Get(), changed, IID_PPV_ARGS(out));
        CoTaskMemFree(changed);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE LinkItem(IShellItem*, IShellItem*, LPCWSTR, TRANSFER_SOURCE_FLAGS,
                                       IShellItem** out) override {
        if (out)
            *out = nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE ApplyPropertiesToItem(IShellItem*, IShellItem** out) override {
        if (out)
            *out = nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE GetDefaultDestinationName(IShellItem*, IShellItem*,
                                                        LPWSTR* out) override {
        if (out)
            *out = nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE EnterFolder(IShellItem*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE LeaveFolder(IShellItem*) override { return E_NOTIMPL; }
};
