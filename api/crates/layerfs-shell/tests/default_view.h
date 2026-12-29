// Exercise the Windows-provided editor inside this noninteractive test process.
// Every key is directed to a focused child of this thread's own DefView.
struct DefaultChecks {
    Host& host;
    ComPtr<IFolderView2> rows;
    explicit DefaultChecks(Host& window) : host(window) {}
    struct Free {
        using pointer = PITEMID_CHILD;
        void operator()(PITEMID_CHILD id) const noexcept { CoTaskMemFree(id); }
    };
    using Item = std::unique_ptr<ITEMIDLIST, Free>;
    Item item(int index) const {
        PITEMID_CHILD child = nullptr;
        if (rows->Item(index, &child) != S_OK) {
            CoTaskMemFree(child);
            return {};
        }
        return Item(child);
    }
    int find(PCWSTR name) const {
        int count = -1;
        if (rows->ItemCount(SVGIO_ALLVIEW, &count) != S_OK || count < 0 ||
            static_cast<size_t>(count) != sample.entries.size())
            return -2;
        int match = -1;
        for (int i = 0; i < count; ++i) {
            auto id = item(i);
            wchar_t text[300]{};
            STRRET value{};
            if (!id || host.folder->GetDisplayNameOf(id.get(), SHGDN_INFOLDER, &value) != S_OK ||
                FAILED(StrRetToBufW(&value, id.get(), text, 300)))
                return -2;
            if (!wcscmp(text, name)) {
                if (match != -1)
                    return -2;
                match = i;
            }
        }
        return match;
    }
    bool key(WORD code, LPARAM flags) {
        HWND end = GetFocus();
        if (!own(host.frame, end) || !own(host.top, end))
            return false;
        MSG msg{};
        msg.hwnd = end;
        msg.wParam = code;
        msg.lParam = flags;
        msg.message = WM_KEYDOWN;
        host.dispatch(msg);
        pump(75);
        return true;
    }
    HWND start(PCWSTR name, bool command = false) {
        const int index = find(name);
        if (index < 0 || rows->SelectItem(index, SVSI_SELECT | SVSI_FOCUSED | SVSI_ENSUREVISIBLE |
                                                     SVSI_DESELECTOTHERS) != S_OK)
            return nullptr;
        pump(45);
        int focused = -1;
        if (!own(host.frame, GetFocus()) || rows->GetFocusedItem(&focused) != S_OK ||
            focused != index)
            return nullptr;
        if (command) {
            if (rows->DoRename() != S_OK)
                return nullptr;
            pump(90);
        } else if (!key(VK_F2, 0x3c0001))
            return nullptr;
        Edit edit{host.top, name, nullptr, 0};
        EnumChildWindows(host.frame, find_editor, reinterpret_cast<LPARAM>(&edit));
        return edit.n == 1 && own(host.frame, edit.window) && GetFocus() == edit.window
                   ? edit.window
                   : nullptr;
    }
    bool titled(PCWSTR label) const {
        wchar_t title[180]{};
        return GetWindowTextW(host.top, title, 180) > 0 && wcscmp(title, label) == 0;
    }
    bool change(HWND editor, PCWSTR text) {
        if (!editor || !own(host.frame, editor) || GetFocus() != editor)
            return false;
        SendMessageW(editor, EM_SETSEL, 0, -1);
        SendMessageW(editor, EM_REPLACESEL, TRUE, reinterpret_cast<LPARAM>(text));
        wchar_t got[265]{};
        return GetWindowTextW(editor, got, 265) > 0 && !wcscmp(got, text);
    }
    bool renamed(PCWSTR before, PCWSTR after) {
        auto index = find(before);
        if (index < 0 || find(after) != -1)
            return false;
        auto original = item(index);
        HWND editor = start(before);
        if (!original || !change(editor, after) || !key(VK_RETURN, 0x1c0001) ||
            own(host.frame, editor) || !titled(L"LayerFS — Name changed") || find(before) != -1 ||
            find(after) < 0)
            return false;
        PCUITEMID_CHILD old = original.get();
        SFGAOF flags = SFGAO_CANRENAME;
        return host.folder->GetAttributesOf(1, &old, &flags) == S_OK && !(flags & SFGAO_CANRENAME);
    }
    bool cancel(PCWSTR before, bool command) {
        HWND editor = start(before, command);
        return change(editor, L"discard-this-edit") && key(VK_ESCAPE, 0x10001) &&
               !own(host.frame, editor) && find(before) >= 0;
    }
    bool dismiss(PCWSTR before) {
        HWND editor = start(before);
        if (!change(editor, L"discard-on-blur") || !own(host.top, host.inside))
            return false;
        if (!key(VK_RETURN, 0x401c0002) || GetFocus() != editor)
            return false;
        SetFocus(host.inside);
        pump(110);
        bool dismissed = !own(host.frame, editor) && find(before) >= 0 &&
                         find(L"discard-on-blur") == -1 && !host.uncertain;
        SetFocus(host.frame);
        pump(50);
        return dismissed;
    }
    bool invalid(PCWSTR text) {
        HWND editor = start(sample.before.c_str());
        if (!editor)
            return false;
        if (!SetWindowTextW(editor, text))
            return false;
        wchar_t got[270]{};
        if (!GetWindowTextW(editor, got, 270) || wcscmp(got, text) || !key(VK_RETURN, 0x1c0001) ||
            GetFocus() != editor || !titled(L"LayerFS — Choose another name in the same folder"))
            return false;
        return key(VK_ESCAPE, 0x10001) && !own(host.frame, editor);
    }
    bool occupied(PCWSTR from, PCWSTR taken) {
        if (find(taken) < 0)
            return false;
        HWND editor = start(from);
        return change(editor, taken) && key(VK_RETURN, 0x1c0001) && !own(host.frame, editor) &&
               titled(L"LayerFS — A sibling already has this name") && find(taken) >= 0 &&
               find(from) >= 0 && !host.uncertain;
    }
    // Exercise the initial keyboard path without injecting a selection through COM.
    bool firstRow() {
        pump(110);
        int count = -1, index = -1, focus = -1, total = -1;
        if (rows->ItemCount(SVGIO_ALLVIEW, &total) != S_OK || total < 1 ||
            rows->ItemCount(SVGIO_SELECTION, &count) != S_OK || count != 0 ||
            rows->GetFocusedItem(&focus) != S_OK || focus != 0 || !own(host.frame, GetFocus()) ||
            !key(VK_SPACE, 0x390001) || rows->ItemCount(SVGIO_SELECTION, &count) != S_OK ||
            count != 1 || rows->GetSelectedItem(-1, &index) != S_OK || index != 0)
            return false;
        if (total > 1 && (!key(VK_DOWN, 0x1500001) || rows->GetSelectedItem(-1, &index) != S_OK ||
                          index != 1 || !key(VK_END, 0x14f0001) ||
                          rows->GetSelectedItem(-1, &index) != S_OK || index != total - 1))
            return false;
        if (!key(VK_HOME, 0x1470001) || rows->ItemCount(SVGIO_SELECTION, &count) != S_OK ||
            count != 1 || rows->GetSelectedItem(-1, &index) != S_OK || index != 0 ||
            rows->GetFocusedItem(&focus) != S_OK || focus != index)
            return false;
        auto current = item(index);
        wchar_t name[300]{};
        STRRET value{};
        if (!current ||
            host.folder->GetDisplayNameOf(current.get(), SHGDN_INFOLDER, &value) != S_OK ||
            FAILED(StrRetToBufW(&value, current.get(), name, 300)) || !key(VK_F2, 0x3c0001))
            return false;
        Edit edit{host.top, name, nullptr, 0};
        EnumChildWindows(host.frame, find_editor, reinterpret_cast<LPARAM>(&edit));
        return edit.n == 1 && own(host.frame, edit.window) && GetFocus() == edit.window &&
               key(VK_ESCAPE, 0x10001) && !own(host.frame, edit.window) && find(name) >= 0;
    }
    int run() {
        OwnModal guard;
        ComPtr<IShellFolder> bound;
        if (!host.system || FAILED(host.view.As(&rows)) || !rows ||
            FAILED(rows->GetFolder(IID_PPV_ARGS(&bound))) || bound.Get() != host.folder.Get())
            return 130;
        if (!firstRow())
            return 150;
        fprintf(stderr, "initial_selected=0 space=1 home=1 keyboard_f2=1 ");
        SetActiveWindow(host.top);
        SetFocus(host.frame);
        pump(250);
        auto src = sample.before.c_str(), dst = sample.after.c_str();
        int index = find(src);
        if (index < 0)
            return 131;
        auto original = item(index);
        if (!original)
            return 132;
        PITEMID_CHILD output = nullptr;
        if (host.folder->SetNameOf(host.inside, original.get(), dst, SHGDN_INFOLDER, &output) !=
                E_ABORT ||
            output)
            return 133;
        if (!cancel(src, true))
            return 134;
        fprintf(stderr, "defview=1 dorename=1 unarmed=0 ");
        if (!dismiss(src))
            return 149;
        fprintf(stderr, "blur=1 repeated=0 ");
        if (sample.batch) {
            if (!cancel(src, false))
                return 135;
            if (!invalid(L"bad\\leaf"))
                return 136;
            if (!invalid(L".nfs.12345678.90Af"))
                return 137;
            if (!invalid(L"CON.txt"))
                return 138;
            if (!invalid(L"bad."))
                return 139;
            if (!invalid(wstring(256, L'x').c_str()))
                return 140;
            if (!occupied(src, sample.taken.c_str()))
                return 141;
            fprintf(stderr, "invalid=5 occupied=1 ");
        }
        if (sample.cancel) {
            if (!cancel(src, false))
                return 142;
        } else if (sample.conflict) {
            if (!occupied(src, dst))
                return 143;
        } else if (sample.unknown) {
            HWND editor = start(src);
            if (!change(editor, dst) || !key(VK_RETURN, 0x1c0001) || !host.uncertain ||
                !titled(L"LayerFS — Check the directory before making more changes") ||
                find(src) < 0 || find(dst) != -1)
                return 144;
            PCUITEMID_CHILD revoked = original.get();
            SFGAOF flags = SFGAO_CANRENAME;
            if (host.folder->GetAttributesOf(1, &revoked, &flags) != S_OK ||
                flags & SFGAO_CANRENAME)
                return 150;
        } else {
            if (!renamed(src, dst))
                return 145;
            if (sample.reuse) {
                if (sample.entries.size() != 2 || !renamed(dst, src) ||
                    !renamed(sample.entries[1].text, dst))
                    return 146;
                PCUITEMID_CHILD old = original.get();
                SFGAOF flags = SFGAO_CANRENAME;
                if (host.folder->GetAttributesOf(1, &old, &flags) != S_OK ||
                    flags & SFGAO_CANRENAME)
                    return 147;
                fprintf(stderr, "stale_rejected=1 ");
            }
        }
        if (guard.canceled || !own(host.top, host.frame))
            return 148;
        fprintf(stderr, "f2=1 modal=0 checked=1 ");
        return 0;
    }
};
