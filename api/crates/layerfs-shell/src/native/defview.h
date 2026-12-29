// The Windows default folder view (DefView) owns selection, label editing and F2.
// Only a single Enter from its focused child can deliver a rename to the owner.
struct NativeInput {
    DWORD thread = GetCurrentThreadId();
    HWND frame = nullptr, owner = nullptr;
    Child original;
    wchar_t text[256]{};
    bool received = false;
    HRESULT result = E_PENDING;
    Child replacement;

    bool read(IShellView* view, MSG* key, IFolderView2* rows) {
        if (!key || key->message != WM_KEYDOWN || key->wParam != VK_RETURN ||
            (key->lParam & (1L << 30)) || !key->hwnd || GetFocus() != key->hwnd ||
            GetKeyState(VK_CONTROL) < 0 || GetKeyState(VK_SHIFT) < 0 || GetKeyState(VK_MENU) < 0 ||
            FAILED(view->GetWindow(&frame)) || !frame || !IsChild(frame, key->hwnd))
            return false;
        DWORD pid = 0;
        owner = GetParent(frame);
        if (!owner)
            return false;
        for (auto w : {owner, frame, key->hwnd}) {
            if (GetWindowThreadProcessId(w, &pid) != thread || pid != GetCurrentProcessId())
                return false;
        }
        wchar_t type[80]{};
        if (!GetClassNameW(key->hwnd, type, 80) ||
            (_wcsicmp(type, L"Edit") && _wcsnicmp(type, L"RichEdit", 8)))
            return false;
        int count = 0, selected = -1, focused = -1;
        if (rows->ItemCount(SVGIO_SELECTION, &count) != S_OK || count != 1 ||
            rows->GetSelectedItem(-1, &selected) != S_OK || selected < 0 ||
            rows->GetFocusedItem(&focused) != S_OK || selected != focused)
            return false;
        PITEMID_CHILD item = nullptr;
        auto hr = rows->Item(selected, &item);
        original.reset(item);
        if (hr != S_OK || !item || !ILIsEmpty(ILNext(item)))
            return false;
        int length = GetWindowTextLengthW(key->hwnd);
        return length > 0 && length <= 255 && GetWindowTextW(key->hwnd, text, 256) == length &&
               leaf(text) && GetFocus() == key->hwnd;
    }

    HRESULT receive(IFolderEdit* folder, HWND sender, PCUITEMID_CHILD child, LPCWSTR dest,
                    SHGDNF flags, PITEMID_CHILD* out) {
        DWORD pid = 0;
        if (thread != GetCurrentThreadId() || !sender || !out || received ||
            GetWindowThreadProcessId(sender, &pid) != thread || pid != GetCurrentProcessId() ||
            sender != owner || GetParent(frame) != owner || flags != SHGDN_INFOLDER ||
            !sameID(original.get(), child) || !dest || wcscmp(text, dest))
            return E_ABORT;
        received = true;
        result = folder->Submit(sender, child, dest, out);
        if (result != S_OK || !*out)
            return E_ABORT;
        replacement.reset(ILCloneChild(*out));
        return S_OK;
    }

    // Update just the PIDL that was acknowledged. Never repeat a rename to
    // repair presentation. DefView owns the new ID after a successful update.
    HRESULT publish(IFolderView2* rows) {
        if (!received)
            return E_INVALIDARG;
        if (result == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS))
            return result;
        ComPtr<IShellFolderView> list;
        if (result != S_OK || !replacement || FAILED(rows->QueryInterface(IID_PPV_ARGS(&list))) ||
            !list)
            return E_ABORT;
        Child check(ILCloneChild(replacement.get()));
        UINT at = UINT_MAX;
        if (!check || list->UpdateObject(original.get(), replacement.get(), &at) != S_OK)
            return E_ABORT;
        replacement.release();
        if (at > INT_MAX)
            return E_ABORT;
        PITEMID_CHILD current = nullptr;
        auto hr = rows->Item(static_cast<int>(at), &current);
        Child observed(current);
        return hr == S_OK && sameID(observed.get(), check.get()) ? S_OK : E_ABORT;
    }
};

struct ActiveInput {
    NativeInput*& slot;
    ActiveInput(NativeInput*& address, NativeInput& value) : slot(address) { slot = &value; }
    ~ActiveInput() { slot = nullptr; }
};
