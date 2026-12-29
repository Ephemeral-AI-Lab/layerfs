// Confirm that the owner observes teardown while the host still holds the
// folder and view. Only this probe's own control can trigger the nested close.
struct CloseCheck {
    Host& host;
    bool intercepted = false;
    HRESULT result = E_PENDING;
    static LRESULT CALLBACK closeUponLabel(HWND w, UINT msg, WPARAM wp, LPARAM lp, UINT_PTR id,
                                           DWORD_PTR state) {
        if (msg == WM_NCDESTROY)
            RemoveWindowSubclass(w, closeUponLabel, id);
        auto probe = reinterpret_cast<CloseCheck*>(state);
        if (msg == WM_SETTEXT && lp && !probe->intercepted &&
            !wcscmp(reinterpret_cast<LPCWSTR>(lp), L"Name changed.")) {
            probe->intercepted = true;
            probe->result = probe->host.view->DestroyViewWindow();
            return TRUE;
        }
        return DefSubclassProc(w, msg, wp, lp);
    }
    bool confirm(bool early) {
        if (early != intercepted)
            return false;
        if (!early)
            result = host.view->DestroyViewWindow();
        HWND current = nullptr;
        if (result != S_OK || !host.folder || !host.view ||
            SUCCEEDED(host.view->GetWindow(&current)) || current || own(host.top, host.frame))
            return false;
        host.frame = nullptr;
        // The parent acknowledges only after the broker terminates. Do not
        // release the retained COM interfaces until that bounded handshake.
        const auto until = GetTickCount64() + 4000;
        auto input = GetStdHandle(STD_INPUT_HANDLE);
        while (GetTickCount64() < until) {
            DWORD waiting = 0;
            if (!PeekNamedPipe(input, nullptr, 0, nullptr, &waiting, nullptr))
                return false;
            if (waiting) {
                char b = 0;
                DWORD used = 0;
                return waiting == 1 && ReadFile(input, &b, 1, &used, nullptr) && used == 1 &&
                       b == (early ? '?' : '!');
            }
            Sleep(15);
        }
        return false;
    }
};
