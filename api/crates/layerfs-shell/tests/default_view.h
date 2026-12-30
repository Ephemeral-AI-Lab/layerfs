// Exercise the callback with this test's own DefView, selection and child IDs.
// The controller counts every attempted change independently.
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
    bool select(int index) {
        if (index < 0 || rows->SelectItem(index, SVSI_SELECT | SVSI_FOCUSED | SVSI_DESELECTOTHERS |
                                                     SVSI_ENSUREVISIBLE) != S_OK)
            return false;
        int count = -1, selected = -1, focus = -1;
        return rows->ItemCount(SVGIO_SELECTION, &count) == S_OK && count == 1 &&
               rows->GetSelectedItem(-1, &selected) == S_OK && selected == index &&
               rows->GetFocusedItem(&focus) == S_OK && focus == index;
    }
    bool refused(HWND sender, PCUITEMID_CHILD child, PCWSTR name, HRESULT code,
                 SHGDNF flags = SHGDN_INFOLDER) {
        PITEMID_CHILD out = nullptr;
        auto hr = host.folder->SetNameOf(sender, child, name, flags, &out);
        Item result(out);
        return hr == code && !result;
    }
    bool revoked(PCUITEMID_CHILD child) {
        SFGAOF flags = SFGAO_CANRENAME;
        return host.folder->GetAttributesOf(1, &child, &flags) == S_OK &&
               !(flags & SFGAO_CANRENAME);
    }
    bool occupied(PCWSTR from, PCWSTR taken) {
        int index = find(from);
        if (find(taken) < 0 || !select(index))
            return false;
        auto src = item(index);
        return src &&
               refused(host.inside, src.get(), taken, HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)) &&
               find(taken) >= 0 && find(from) >= 0 && host.confirmed();
    }
    bool renamed(PCWSTR from, PCWSTR to) {
        int index = find(from);
        if (!select(index) || find(to) != -1)
            return false;
        auto original = item(index);
        PITEMID_CHILD out = nullptr;
        auto hr = host.folder->SetNameOf(host.inside, original.get(), to, SHGDN_INFOLDER, &out);
        Item result(out);
        int at = find(to);
        if (!original || !result || hr != S_OK || at < 0 || find(from) != -1 || !host.confirmed() ||
            !revoked(original.get()))
            return false;
        auto now = item(at);
        return now && ILGetSize(now.get()) == ILGetSize(result.get()) &&
               !memcmp(now.get(), result.get(), ILGetSize(result.get()));
    }
    int run() {
        OwnModal guard;
        ComPtr<IShellFolder> bound;
        if (!host.system || FAILED(host.view.As(&rows)) || !rows ||
            FAILED(rows->GetFolder(IID_PPV_ARGS(&bound))) || bound.Get() != host.folder.Get())
            return 130;
        SetActiveWindow(host.top);
        SetFocus(host.frame);
        pump(110);
        auto src = sample.before.c_str(), dst = sample.after.c_str();
        int index = find(src), count = -1;
        if (index < 0 || rows->ItemCount(SVGIO_SELECTION, &count) != S_OK || count != 0)
            return 131;
        auto original = item(index);
        if (!original)
            return 132;
        if (!refused(host.inside, original.get(), dst, E_ABORT) || !select(index))
            return 133;
        auto sibling = item(index ? 0 : 1);
        if (!sibling || !refused(host.top, original.get(), dst, E_ABORT) ||
            !refused(host.inside, sibling.get(), dst, E_ABORT) ||
            !refused(host.inside, original.get(), dst, E_ABORT, SHGDN_NORMAL))
            return 134;
        if (rows->SelectItem(index, SVSI_DESELECT) != S_OK ||
            rows->ItemCount(SVGIO_SELECTION, &count) != S_OK || count ||
            !refused(host.inside, original.get(), dst, E_ABORT) || find(src) != index ||
            !host.confirmed())
            return 135;
        fprintf(stderr, "defview=1 initial_selected=0 wrong_host=0 wrong_child=0 deselected=0 ");
        if (sample.batch) {
            if (!select(index))
                return 136;
            auto longName = wstring(256, L'x');
            for (auto name :
                 {L"bad\\leaf", L".nfs.12345678.90Af", L"CON.txt", L"bad.", longName.c_str()})
                if (!refused(host.inside, original.get(), name, E_INVALIDARG) ||
                    find(src) != index || !host.confirmed())
                    return 137;
            if (!occupied(src, sample.taken.c_str()))
                return 141;
            fprintf(stderr, "invalid=5 occupied=1 ");
        }
        if (sample.cancel) {
            if (find(src) < 0 || find(dst) != -1)
                return 142;
        } else if (sample.conflict) {
            if (!occupied(src, dst))
                return 143;
        } else if (sample.unknown) {
            if (!select(index) || !refused(host.inside, original.get(), dst, E_ABORT) ||
                host.confirmed() || find(src) < 0 || find(dst) != -1 || !revoked(original.get()))
                return 144;
        } else {
            if (!renamed(src, dst))
                return 145;
            if (sample.reuse) {
                if (sample.entries.size() != 2 || !renamed(dst, src) ||
                    !renamed(sample.entries[1].text, dst))
                    return 146;
                if (!revoked(original.get()) || !select(find(src)) ||
                    !refused(host.inside, original.get(), dst, E_ABORT))
                    return 147;
                fprintf(stderr, "stale_rejected=1 ");
            }
        }
        if (guard.canceled || !own(host.top, host.frame))
            return 148;
        fprintf(stderr, "callback=1 modal=0 checked=1 ");
        return 0;
    }
};
