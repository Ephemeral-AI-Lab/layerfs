// DefView calls IShellFolder::SetNameOf. Check the actual hosting window,
// selection and child identity at the callback boundary.
struct DefaultView {
    HWND frame = nullptr;
    ComPtr<IFolderView2> rows;
    bool changing = false;

    Child selected(HWND sender, PCUITEMID_CHILD item) const {
        auto view = rows;
        if (!frame || !view || !sender || GetParent(frame) != sender || !item)
            return {};
        DWORD pid = 0;
        for (auto window : {frame, sender})
            if (GetWindowThreadProcessId(window, &pid) != GetCurrentThreadId() ||
                pid != GetCurrentProcessId())
                return {};
        int count = 0, selected = -1, focused = -1;
        if (view->ItemCount(SVGIO_SELECTION, &count) != S_OK || count != 1 ||
            view->GetSelectedItem(-1, &selected) != S_OK || selected < 0 ||
            view->GetFocusedItem(&focused) != S_OK || selected != focused)
            return {};
        PITEMID_CHILD p = nullptr;
        auto hr = view->Item(selected, &p);
        Child original(p);
        if (hr != S_OK || !frame || rows.Get() != view.Get() || GetParent(frame) != sender ||
            !sameID(original.get(), item))
            return {};
        return original;
    }

    // Publish only the exact acknowledged replacement. DefView assumes
    // ownership of the cloned identifier after a successful update.
    bool publish(PITEMID_CHILD original, PCUITEMID_CHILD changed) const {
        ComPtr<IShellFolderView> list;
        auto view = rows;
        if (!view || !changed || FAILED(view.As(&list)) || !list)
            return false;
        Child replacement(ILCloneChild(changed));
        UINT at = UINT_MAX;
        if (!replacement || list->UpdateObject(original, replacement.get(), &at) != S_OK)
            return false;
        replacement.release();
        if (at > INT_MAX || rows.Get() != view.Get())
            return false;
        PITEMID_CHILD p = nullptr;
        auto hr = view->Item(static_cast<int>(at), &p);
        Child observed(p);
        return hr == S_OK && rows.Get() == view.Get() && sameID(observed.get(), changed);
    }
};
