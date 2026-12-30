// One operation per focused edit. Verify both the per-item callback and resulting identity.
// No move, copy, overwrite, fallback or replay. Do not hold a catalog lock in Shell callbacks.
struct Progress final : IFileOperationProgressSink, Counted {
    COUNTED_REFS
    Catalog& cat;
    PIDLIST_ABSOLUTE orig = nullptr, home = nullptr;
    PITEMID_CHILD found = nullptr;
    wchar_t text[256]{};
    bool entered = false, done = false, blocked = false;
    HRESULT result = E_PENDING;
    explicit Progress(Catalog& c) : cat(c) {}
    ~Progress() {
        CoTaskMemFree(orig);
        CoTaskMemFree(home);
        CoTaskMemFree(found);
    }
    bool identifier(IShellItem* item, PCIDLIST_ABSOLUTE id) {
        PIDLIST_ABSOLUTE observed = nullptr;
        bool ok = item && SUCCEEDED(SHGetIDListFromObject(item, &observed)) && sameID(observed, id);
        CoTaskMemFree(observed);
        return ok;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id != IID_IUnknown && id != IID_IFileOperationProgressSink)
            return E_NOINTERFACE;
        *out = static_cast<IFileOperationProgressSink*>(this);
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE StartOperations() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE FinishOperations(HRESULT) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE PreRenameItem(DWORD flags, IShellItem* prev, LPCWSTR name) override {

        if (entered || blocked || done || !name || wcscmp(name, text) || !identifier(prev, orig) ||
            (flags & (TSF_RENAME_EXIST | TSF_OVERWRITE_EXIST | TSF_MOVE_AS_COPY_DELETE))) {
            blocked = true;
            return E_ACCESSDENIED;
        }
        entered = true;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE PostRenameItem(DWORD, IShellItem*, LPCWSTR name, HRESULT hr,
                                             IShellItem* changed) override {

        if (done || !entered || !name || wcscmp(name, text)) {
            blocked = true;
            return E_ABORT;
        }
        done = true;
        result = hr;
        if (hr != S_OK)
            return S_OK;
        PIDLIST_ABSOLUTE full = nullptr;
        if (!changed || FAILED(SHGetIDListFromObject(changed, &full)) || !full) {
            blocked = true;
            return E_FAIL;
        }
        Id old, now;
        auto leafId = ILFindLastID(full);
        if (old.unmarshal(ILFindLastID(orig), cat) && now.unmarshal(leafId, cat) &&
            now.folder == old.folder && now.generation > old.generation && now.current(cat) &&
            !wcscmp(now.text, text)) {
            found = ILCloneChild(leafId);
        }
        if (!found || !ILRemoveLastID(full) || !sameID(full, home))
            blocked = true;
        CoTaskMemFree(full);
        return blocked ? E_FAIL : S_OK;
    }
    HRESULT STDMETHODCALLTYPE PreMoveItem(DWORD, IShellItem*, IShellItem*, LPCWSTR) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PostMoveItem(DWORD, IShellItem*, IShellItem*, LPCWSTR, HRESULT,
                                           IShellItem*) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PreCopyItem(DWORD, IShellItem*, IShellItem*, LPCWSTR) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PostCopyItem(DWORD, IShellItem*, IShellItem*, LPCWSTR, HRESULT,
                                           IShellItem*) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PreDeleteItem(DWORD, IShellItem*) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PostDeleteItem(DWORD, IShellItem*, HRESULT, IShellItem*) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PreNewItem(DWORD, IShellItem*, LPCWSTR) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE PostNewItem(DWORD, IShellItem*, LPCWSTR, LPCWSTR, DWORD, HRESULT,
                                          IShellItem*) override {
        blocked = true;
        return E_ABORT;
    }
    HRESULT STDMETHODCALLTYPE UpdateProgress(UINT, UINT) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE ResetTimer() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE PauseTimer() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE ResumeTimer() override { return S_OK; }
};

HRESULT operate(HWND hwnd, PCIDLIST_ABSOLUTE here, IShellFolder* folder, PCUITEMID_CHILD item,
                LPCWSTR dest, PITEMID_CHILD* out, Catalog& listing) {
    ComPtr<IShellItem> chosen;
    HRESULT hr = SHCreateItemWithParent(here, folder, item, IID_PPV_ARGS(&chosen));
    if (FAILED(hr) || !chosen)
        return E_FAIL;
    ComPtr<Progress> audit;
    audit.Attach(new (std::nothrow) Progress(listing));
    if (!audit)
        return E_OUTOFMEMORY;
    audit->orig = ILCombine(here, item);
    audit->home = ILCloneFull(here);
    wcscpy_s(audit->text, dest);
    if (!audit->orig || !audit->home || !audit->identifier(chosen.Get(), audit->orig))
        return E_ACCESSDENIED;
    SFGAOF flags = 0;
    hr = chosen->GetAttributes(SFGAO_FILESYSTEM | SFGAO_CANRENAME, &flags);
    if (FAILED(hr) || (flags & SFGAO_FILESYSTEM) || !(flags & SFGAO_CANRENAME))
        return E_ACCESSDENIED;
    ComPtr<IFileOperation> op;
    if (FAILED(CoCreateInstance(CLSID_FileOperation, nullptr, CLSCTX_INPROC_SERVER,
                                IID_PPV_ARGS(&op))) ||
        !op)
        return E_FAIL;
    if (FAILED(op->SetOwnerWindow(hwnd)) ||
        FAILED(op->SetOperationFlags(FOF_SILENT | FOF_NOERRORUI | FOFX_EARLYFAILURE)))
        return E_FAIL;
    DWORD key = 0;
    hr = op->Advise(audit.Get(), &key);
    if (FAILED(hr))
        return hr;
    hr = op->RenameItem(chosen.Get(), dest, nullptr);
    if (hr != S_OK) {
        op->Unadvise(key);
        return E_FAIL;
    }

    hr = op->PerformOperations();
    BOOL aborted = TRUE;
    auto check = op->GetAnyOperationsAborted(&aborted);
    auto unadvise = op->Unadvise(key);

    if (check != S_OK || unadvise != S_OK || audit->blocked || !audit->entered || !audit->done)
        return E_FAIL;
    if (audit->result == E_ABORT && hr == E_ABORT && !audit->found) {
        Guard held(listing);
        if (listing.outcome == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS))
            return listing.outcome;
    }
    if (hr != S_OK || audit->result != S_OK || aborted || !audit->found)
        return E_FAIL;
    *out = audit->found;
    audit->found = nullptr;
    return S_OK;
}
HRESULT shellRename(HWND hwnd, IShellFolder* owner, PCUITEMID_CHILD item, LPCWSTR dest,
                    PITEMID_CHILD* out) {
    ComPtr<IFolderEdit> bound;
    auto hr = owner->QueryInterface(IID_PPV_ARGS(&bound));
    if (FAILED(hr) || !bound)
        return E_ACCESSDENIED;
    return bound->Submit(hwnd, item, dest, out);
}
