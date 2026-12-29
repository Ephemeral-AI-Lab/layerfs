// Windows owns the list editor. Only a completed label change can request a rename.
struct FreeChild {
    using pointer = PITEMID_CHILD;
    void operator()(PITEMID_CHILD item) const noexcept { CoTaskMemFree(item); }
};
using Child = std::unique_ptr<ITEMID_CHILD, FreeChild>;
struct NativeView final : IShellView, Counted {
    COUNTED_REFS
    ComPtr<IShellFolder> folder;
    ComPtr<IShellBrowser> browser;
    Catalog& listing;
    HWND frame = nullptr, list = nullptr, status = nullptr;
    static constexpr int kindWidth = 124;
    bool icons = false;
    HINSTANCE module = nullptr;
    ATOM klass = 0;
    std::vector<Child> rows;
    int editing = -1;
    bool entering = false, closing = false;
    NativeView(IShellFolder* owner, Catalog& data) : folder(owner), listing(data) {}
    ~NativeView() {
        if (klass)
            UnregisterClassW(MAKEINTATOM(klass), module);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id != IID_IUnknown && id != IID_IShellView && id != IID_IOleWindow)
            return E_NOINTERFACE;
        *out = static_cast<IShellView*>(this);
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetWindow(HWND* out) override {
        if (!out)
            return E_POINTER;
        *out = frame;
        return frame ? S_OK : E_FAIL;
    }
    HRESULT STDMETHODCALLTYPE ContextSensitiveHelp(BOOL) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE TranslateAcceleratorW(MSG*) override { return S_FALSE; }
    HRESULT STDMETHODCALLTYPE EnableModeless(BOOL) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE UIActivate(UINT state) override {
        if (!frame || !list)
            return E_UNEXPECTED;
        if ((state == SVUIA_ACTIVATE_FOCUS || state == SVUIA_ACTIVATE_NOFOCUS) &&
            !listing.change.activate(frame))
            return E_ACCESSDENIED;
        if (state == SVUIA_ACTIVATE_FOCUS && editing < 0)
            SetFocus(list);
        return S_OK;
    }
    // Use only the two generic stock icons. No lookup for a client-supplied
    // extension and no file reads on the NFS attachment.
    bool stockIcons() {
        auto images = ImageList_Create(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON),
                                       ILC_COLOR32 | ILC_MASK, 2, 0);
        if (!images)
            return false;
        for (auto kind : {SIID_DOCNOASSOC, SIID_FOLDER}) {
            SHSTOCKICONINFO icon{};
            icon.cbSize = sizeof(icon);
            if (FAILED(SHGetStockIconInfo(kind, SHGSI_ICON | SHGSI_SMALLICON, &icon)) ||
                !icon.hIcon) {
                ImageList_Destroy(images);
                return false;
            }
            const auto index = ImageList_AddIcon(images, icon.hIcon);
            DestroyIcon(icon.hIcon);
            if (index != (kind == SIID_FOLDER ? 1 : 0)) {
                ImageList_Destroy(images);
                return false;
            }
        }
        // The list owns the image list until its window is destroyed.
        ListView_SetImageList(list, images, LVSIL_SMALL);
        if (ListView_GetImageList(list, LVSIL_SMALL) == images)
            return true;
        ImageList_Destroy(images);
        return false;
    }

    HRESULT STDMETHODCALLTYPE Refresh() override {
        if (!frame || !list || editing != -1 || entering || closing)
            return E_UNEXPECTED;
        ComPtr<IEnumIDList> en;
        auto hr = folder->EnumObjects(frame, SHCONTF_FOLDERS | SHCONTF_NONFOLDERS, &en);
        if (FAILED(hr))
            return hr;
        if (!ListView_DeleteAllItems(list))
            return E_FAIL;
        rows.clear();
        if (hr == S_FALSE)
            return S_OK;
        if (!en)
            return E_UNEXPECTED;
        for (;;) {
            PITEMID_CHILD item = nullptr;
            hr = en->Next(1, &item, nullptr);
            Child id(item);
            if (hr == S_FALSE)
                return S_OK;
            if (hr != S_OK || !id)
                return FAILED(hr) ? hr : E_UNEXPECTED;
            STRRET name{};
            wchar_t buf[256]{};
            hr = folder->GetDisplayNameOf(id.get(), SHGDN_INFOLDER | SHGDN_FOREDITING, &name);
            if (FAILED(hr))
                return hr;
            hr = StrRetToBufW(&name, id.get(), buf, 256);
            if (FAILED(hr) || !leaf(buf))
                return E_INVALIDARG;
            SFGAOF type = SFGAO_FOLDER;
            PCUITEMID_CHILD child = id.get();
            if (folder->GetAttributesOf(1, &child, &type) != S_OK)
                return E_FAIL;
            const bool directory = (type & SFGAO_FOLDER) != 0;
            if (rows.size() >= size_t(INT_MAX))
                return HRESULT_FROM_WIN32(ERROR_ARITHMETIC_OVERFLOW);
            try {
                rows.emplace_back(std::move(id));
            } catch (...) {
                return E_OUTOFMEMORY;
            }
            LVITEMW row{};
            row.mask = LVIF_TEXT | (icons ? LVIF_IMAGE : 0);
            row.iImage = directory ? 1 : 0;
            row.iItem = int(rows.size() - 1);
            row.pszText = buf;
            if (ListView_InsertItem(list, &row) != row.iItem)
                return E_FAIL;
            wchar_t file[] = L"File", subfolder[] = L"Folder";
            row.iSubItem = 1;
            row.pszText = directory ? subfolder : file;
            if (!SendMessageW(list, LVM_SETITEMTEXTW, row.iItem, reinterpret_cast<LPARAM>(&row)))
                return E_FAIL;
        }
    }
    bool selected(int i) const {
        return list && !closing && i >= 0 && size_t(i) < rows.size() &&
               ListView_GetSelectedCount(list) == 1 &&
               ListView_GetNextItem(list, -1, LVNI_SELECTED | LVNI_FOCUSED) == i;
    }
    bool beginLabel(int i) {
        if (editing >= 0 || entering || !selected(i))
            return false;
        PCUITEMID_CHILD target = rows[i].get();
        SFGAOF flags = SFGAO_CANRENAME;
        if (folder->GetAttributesOf(1, &target, &flags) != S_OK || !(flags & SFGAO_CANRENAME))
            return false;
        editing = i;
        return true;
    }
    bool finishLabel(const LVITEMW& label) {
        const int i = editing;
        editing = -1;
        if (entering || label.iItem != i || label.iSubItem != 0 || !selected(i))
            return false;
        if (!label.pszText) {
            if (status)
                SetWindowTextW(status, L"Rename canceled.");
            return false;
        }
        entering = true;
        wchar_t text[256]{};
        HRESULT hr = E_INVALIDARG;
        if (auto n = wcsnlen_s(label.pszText, 256); n && n < 256 && leaf(label.pszText)) {
            wcscpy_s(text, label.pszText);
            PITEMID_CHILD changed = nullptr;
            hr = shellRename(frame, folder.Get(), rows[i].get(), text, &changed);
            Child revised(changed);
            if (hr == S_OK) {
                if (!revised || !selected(i)) {
                    Guard held(listing);
                    listing.unsure = true;
                    listing.change.unconfirmed();
                    hr = E_ABORT;
                } else {
                    rows[i] = std::move(revised);
                }
            }
        }
        const auto message =
            hr == S_OK           ? L"Name changed."
            : hr == E_INVALIDARG ? L"Choose another name in the same folder."
            : hr == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)
                ? L"A sibling already has this name."
                : L"Rename unconfirmed. Check the directory before making more changes.";
        if (status)
            SetWindowTextW(status, message);
        if (browser)
            browser->SetStatusTextSB(message);
        entering = false;
        if (closing)
            releaseView();
        // The list commits the supplied label only on TRUE. A cancelled edit
        // has no text, and an unconfirmed change must leave the label alone.
        return !closing && hr == S_OK;
    }
    LRESULT notify(NMHDR* info) {
        if (!info || !list || info->hwndFrom != list)
            return 0;
        if (info->code == NM_SETFOCUS && browser)
            browser->OnViewWindowActive(this);
        if (info->code == LVN_BEGINLABELEDITW)
            return !beginLabel(reinterpret_cast<NMLVDISPINFOW*>(info)->item.iItem);
        if (info->code == LVN_ENDLABELEDITW)
            return finishLabel(reinterpret_cast<NMLVDISPINFOW*>(info)->item);
        return 0;
    }
    // Explorer may retain the folder after navigation. End the single lease
    // when its view is destroyed, even if other COM references remain. Never
    // report an orderly close over a rename still being completed by the Shell.
    void releaseView() {
        {
            Guard held(listing);
            listing.attached = false;
            if (listing.busy || listing.armed || entering) {
                listing.unsure = true;
                listing.change.unconfirmed();
                return;
            }
        }
        listing.change.close();
    }
    static LRESULT CALLBACK procedure(HWND w, UINT msg, WPARAM wp, LPARAM lp) {
        auto self = reinterpret_cast<NativeView*>(GetWindowLongPtrW(w, GWLP_USERDATA));
        if (msg == WM_NCCREATE) {
            self = static_cast<NativeView*>(reinterpret_cast<CREATESTRUCTW*>(lp)->lpCreateParams);
            if (!self)
                return FALSE;
            SetWindowLongPtrW(w, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(self));
            self->AddRef();
            self->frame = w;
            return TRUE;
        }
        if (!self)
            return DefWindowProcW(w, msg, wp, lp);
        switch (msg) {
        case WM_SIZE:
            if (self->editing >= 0 && self->list)
                ListView_CancelEditLabel(self->list);
            if (self->list) {
                auto width = LOWORD(lp);
                int h = std::max(0, int(HIWORD(lp)) - 28);
                MoveWindow(self->list, 0, 0, width, h, TRUE);
                if (self->status)
                    MoveWindow(self->status, 8, h + 4, std::max(0, int(width) - 16), 24, TRUE);
                ListView_SetColumnWidth(self->list, 0, std::max(120, int(width) - 28 - kindWidth));
            }
            return 0;
        case WM_SETFOCUS:
            if (self->list)
                SetFocus(self->list);
            return 0;
        case WM_NOTIFY: {
            self->AddRef();
            auto r = self->notify(reinterpret_cast<NMHDR*>(lp));
            self->Release();
            return r;
        }
        case WM_NCDESTROY:
            SetWindowLongPtrW(w, GWLP_USERDATA, 0);
            self->closing = true;
            self->releaseView();
            self->list = nullptr;
            self->status = nullptr;
            self->editing = -1;
            self->frame = nullptr;
            self->browser.Reset();
            self->Release();
            return DefWindowProcW(w, msg, wp, lp);
        }
        return DefWindowProcW(w, msg, wp, lp);
    }
    HRESULT STDMETHODCALLTYPE CreateViewWindow(IShellView*, LPCFOLDERSETTINGS, IShellBrowser* site,
                                               RECT* rect, HWND* out) override {
        if (!site || !out || !rect)
            return E_POINTER;
        *out = nullptr;
        if (frame || closing || klass)
            return E_UNEXPECTED;
        HWND parent = nullptr;
        if (FAILED(site->GetWindow(&parent)) || !parent)
            return E_INVALIDARG;
        INITCOMMONCONTROLSEX init{sizeof(init), ICC_LISTVIEW_CLASSES};
        if (!InitCommonControlsEx(&init))
            return E_FAIL;
        if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                                    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                                reinterpret_cast<LPCWSTR>(&kFolder), &module))
            return E_FAIL;
        GUID id{};
        wchar_t title[48]{};
        if (FAILED(CoCreateGuid(&id)) || !StringFromGUID2(id, title, 48))
            return E_FAIL;
        WNDCLASSW wc{};
        wc.hInstance = module;
        wc.lpfnWndProc = procedure;
        wc.hbrBackground = GetSysColorBrush(COLOR_WINDOW);
        wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
        wc.lpszClassName = title;
        klass = RegisterClassW(&wc);
        if (!klass)
            return E_FAIL;
        const int width = rect->right - rect->left, height = rect->bottom - rect->top;
        if (!CreateWindowExW(WS_EX_CONTROLPARENT, MAKEINTATOM(klass), L"LayerFS",
                             WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS, rect->left, rect->top,
                             width, height, parent, nullptr, module, this))
            return E_FAIL;
        browser = site;
        list =
            CreateWindowExW(0, WC_LISTVIEWW, L"",
                            WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SHOWSELALWAYS |
                                LVS_EDITLABELS | LVS_SINGLESEL | LVS_NOSORTHEADER,
                            0, 0, width, std::max(0, height - 28), frame, nullptr, module, nullptr);
        status = CreateWindowExW(0, WC_STATICW, L"Select an item to edit its name.",
                                 WS_CHILD | WS_VISIBLE | SS_LEFT | SS_NOPREFIX, 8,
                                 std::max(0, height - 24), std::max(0, width - 16), 24, frame,
                                 nullptr, module, nullptr);
        if (!list || !status) {
            DestroyViewWindow();
            return E_FAIL;
        }
        SendMessageW(status, WM_SETFONT, SendMessageW(list, WM_GETFONT, 0, 0), TRUE);
        ListView_SetExtendedListViewStyle(list, LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER |
                                                    LVS_EX_LABELTIP);
        ListView_SetUnicodeFormat(list, TRUE);
        icons = stockIcons();
        wchar_t label[] = L"Name";
        LVCOLUMNW col{};
        col.mask = LVCF_WIDTH | LVCF_TEXT;
        col.cx = std::max(120, width - 28 - kindWidth);
        col.pszText = label;
        if (ListView_InsertColumn(list, 0, &col) != 0) {
            DestroyViewWindow();
            return E_FAIL;
        }
        wchar_t kind[] = L"Type";
        col.cx = kindWidth;
        col.pszText = kind;
        if (ListView_InsertColumn(list, 1, &col) != 1) {
            DestroyViewWindow();
            return E_FAIL;
        }
        const auto hr = Refresh();
        if (FAILED(hr)) {
            DestroyViewWindow();
            return hr;
        }
        if (ListView_GetSelectedCount(list)) {
            DestroyViewWindow();
            return E_FAIL;
        }
        *out = frame;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE DestroyViewWindow() override {
        closing = true;
        if (editing >= 0 && list)
            ListView_CancelEditLabel(list);
        if (frame && !DestroyWindow(frame))
            return E_FAIL;
        if (klass && UnregisterClassW(MAKEINTATOM(klass), module))
            klass = 0;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetCurrentInfo(LPFOLDERSETTINGS out) override {
        if (!out)
            return E_POINTER;
        *out = {FVM_DETAILS, FWF_SINGLESEL | FWF_SHOWSELALWAYS | FWF_FULLROWSELECT};
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE AddPropertySheetPages(DWORD, LPFNSVADDPROPSHEETPAGE,
                                                    LPARAM) override {
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE SaveViewState() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE SelectItem(PCUITEMID_CHILD item, SVSIF flags) override {
        if (!list)
            return E_UNEXPECTED;
        if (!item) {
            if (flags & SVSI_DESELECTOTHERS) {
                ListView_SetItemState(list, -1, 0, LVIS_SELECTED);
                return S_OK;
            }
            return E_INVALIDARG;
        }
        for (int i = 0; i < int(rows.size()); ++i) {
            if (ILGetSize(rows[i].get()) != ILGetSize(item) ||
                memcmp(rows[i].get(), item, ILGetSize(item)))
                continue;
            UINT state = 0;
            if (flags & SVSI_SELECT)
                state |= LVIS_SELECTED;
            if (flags & SVSI_FOCUSED)
                state |= LVIS_FOCUSED;
            ListView_SetItemState(list, i, state, LVIS_SELECTED | LVIS_FOCUSED);
            if (flags & SVSI_ENSUREVISIBLE)
                ListView_EnsureVisible(list, i, FALSE);
            if ((flags & SVSI_EDIT) == SVSI_EDIT && !ListView_EditLabel(list, i))
                return E_ABORT;
            return S_OK;
        }
        return HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND);
    }
    HRESULT STDMETHODCALLTYPE GetItemObject(UINT what, REFIID riid, void** out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if ((what & SVGIO_TYPE_MASK) == SVGIO_BACKGROUND)
            return folder->QueryInterface(riid, out);
        if (!list || (what & SVGIO_TYPE_MASK) != SVGIO_SELECTION)
            return E_NOINTERFACE;
        auto i = ListView_GetNextItem(list, -1, LVNI_SELECTED);
        if (i < 0 || size_t(i) >= rows.size())
            return E_NOINTERFACE;
        PCUITEMID_CHILD target = rows[i].get();
        return folder->GetUIObjectOf(frame, 1, &target, riid, nullptr, out);
    }
};
