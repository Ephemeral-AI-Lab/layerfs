#pragma once
#include "channel.h"

// An explicit, registration-free Windows host for the same view. No search of
// other windows. The foreground controller supplies one private local marker.
struct Host {
    HWND top = nullptr, inside = nullptr, frame = nullptr;
    ComPtr<IExplorerBrowser> browser;
    ComPtr<IShellBrowser> site;
    ComPtr<IShellFolder> folder;
    ComPtr<IShellView> view;
    PIDLIST_ABSOLUTE root = nullptr;
    ComPtr<IWindowsView> system;
    bool initialized = false, uncertain = false;

    Host() = default;
    Host(const Host&) = delete;
    Host& operator=(const Host&) = delete;
    ~Host() {
        if (frame && view) {
            view->UIActivate(SVUIA_DEACTIVATE);
            view->DestroyViewWindow();
        }
        frame = nullptr;
        view.Reset();
        system.Reset();
        folder.Reset();
        site.Reset();
        if (initialized)
            browser->Destroy();
        browser.Reset();
        CoTaskMemFree(root);
        if (top && IsWindow(top))
            DestroyWindow(top);
    }

    static bool owned(HWND parent, HWND child) {
        DWORD process = 0;
        return child && IsChild(parent, child) &&
               GetWindowThreadProcessId(child, &process) == GetCurrentThreadId() &&
               process == GetCurrentProcessId();
    }

    static LRESULT CALLBACK procedure(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        auto self = reinterpret_cast<Host*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (msg == WM_NCCREATE) {
            self = static_cast<Host*>(reinterpret_cast<CREATESTRUCTW*>(lp)->lpCreateParams);
            if (!self)
                return FALSE;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(self));
        }
        if (self && msg == WM_SETFOCUS && self->frame && owned(hwnd, self->frame)) {
            SetFocus(self->frame);
            return 0;
        }
        if (self && msg == WM_SIZE && wp != SIZE_MINIMIZED && self->frame && self->inside &&
            self->initialized) {
            RECT rect{};
            if (GetClientRect(hwnd, &rect) && SUCCEEDED(self->browser->SetRect(nullptr, rect)) &&
                GetClientRect(self->inside, &rect))
                MoveWindow(self->frame, 0, 0, rect.right, rect.bottom, TRUE);
            return 0;
        }
        if (msg == WM_CLOSE) {
            PostQuitMessage(0);
            return 0;
        }
        if (msg == WM_NCDESTROY)
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    int open(LPCWSTR marker, bool useDefault = false) {
        wchar_t id[39]{};
        if (!marker || !stageId(marker, id))
            return 10;
        bridge::Session session;
        if (!session.init())
            return 11;
        wchar_t drive[] = {marker[0], L':', L'\\', 0};
        if (GetDriveTypeW(drive) != DRIVE_FIXED)
            return 12;
        wchar_t local[MAX_PATH]{};
        if (wcscpy_s(local, marker))
            return 12;
        for (;;) {
            DWORD flags = GetFileAttributesW(local);
            if (flags == INVALID_FILE_ATTRIBUTES || !(flags & FILE_ATTRIBUTE_DIRECTORY) ||
                (flags & FILE_ATTRIBUTE_REPARSE_POINT))
                return 12;
            if (PathIsRootW(local))
                break;
            if (!PathRemoveFileSpecW(local))
                return 12;
        }
        if (FAILED(SHParseDisplayName(marker, nullptr, &root, 0, nullptr)) || !root)
            return 13;
        if (FAILED(
                CoCreateInstance(kFolder, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&folder))) ||
            !folder)
            return 14;
        wchar_t loaded[MAX_PATH]{}, parent[MAX_PATH]{};
        HMODULE module = GetModuleHandleW(L"LayerFSView.dll");
        DWORD a = GetModuleFileNameW(nullptr, parent, MAX_PATH),
              b = module ? GetModuleFileNameW(module, loaded, MAX_PATH) : 0;
        if (!a || a >= MAX_PATH || !b || b >= MAX_PATH || !PathRemoveFileSpecW(parent) ||
            !PathAppendW(parent, L"LayerFSView.dll") || _wcsicmp(loaded, parent))
            return 15;
        ComPtr<IPersistFolder2> ownedFolder;
        CLSID idOfClass{};
        if (FAILED(folder.As(&ownedFolder)) || FAILED(ownedFolder->GetClassID(&idOfClass)) ||
            idOfClass != kFolder || ownedFolder->Initialize(root) != S_OK)
            return 16;

        WNDCLASSW cls{};
        cls.hInstance = GetModuleHandleW(nullptr);
        cls.lpfnWndProc = procedure;
        cls.lpszClassName = L"LayerFS.NativeFolder.Window";
        cls.hCursor = LoadCursorW(nullptr, IDC_ARROW);
        cls.hbrBackground = GetSysColorBrush(COLOR_WINDOW);
        if (!RegisterClassW(&cls))
            return 17;
        top = CreateWindowExW(0, cls.lpszClassName, L"LayerFS — Rename",
                              WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT,
                              840, 550, nullptr, nullptr, cls.hInstance, this);
        if (!top)
            return 18;
        RECT rc{};
        FOLDERSETTINGS fs{FVM_DETAILS, FWF_SINGLESEL | FWF_NOBROWSERVIEWSTATE | FWF_NOGROUPING |
                                           FWF_FULLROWSELECT | FWF_SHOWSELALWAYS};
        if (useDefault)
            fs.fFlags |= FWF_NOENUMREFRESH | FWF_NOWEBVIEW;
        if (!GetClientRect(top, &rc) ||
            FAILED(CoCreateInstance(CLSID_ExplorerBrowser, nullptr, CLSCTX_INPROC_SERVER,
                                    IID_PPV_ARGS(&browser))) ||
            !browser)
            return 19;
        if (FAILED(browser->SetOptions(static_cast<EXPLORER_BROWSER_OPTIONS>(
                EBO_NOTRAVELLOG | EBO_NOPERSISTVIEWSTATE | EBO_NOBORDER))) ||
            FAILED(browser->Initialize(top, &rc, &fs)))
            return 20;
        initialized = true;
        if (FAILED(
                IUnknown_QueryService(browser.Get(), SID_STopLevelBrowser, IID_PPV_ARGS(&site))) ||
            !site || FAILED(site->GetWindow(&inside)) || !owned(top, inside) ||
            !GetClientRect(inside, &rc))
            return 21;
        if (useDefault) {
            if (FAILED(folder.As(&system)) || !system || system->CreateDefault(&view) != S_OK ||
                !view)
                return 22;
        } else if (FAILED(folder->CreateViewObject(inside, IID_PPV_ARGS(&view))) || !view)
            return 22;
        if (FAILED(view->CreateViewWindow(nullptr, &fs, site.Get(), &rc, &frame)) ||
            !owned(inside, frame))
            return 23;
        ComPtr<IShellFolder> source;
        if (useDefault) {
            if (GetParent(frame) != inside)
                return 24;
            SetWindowTextW(top, L"LayerFS — Loading directory");
        } else if (FAILED(view->GetItemObject(SVGIO_BACKGROUND, IID_PPV_ARGS(&source))) ||
                   source.Get() != folder.Get())
            return 24;
        ShowWindow(top, SW_SHOWNORMAL);
        ShowWindow(frame, SW_SHOWNOACTIVATE);
        UpdateWindow(top);
        if (FAILED(view->UIActivate(SVUIA_ACTIVATE_FOCUS)))
            return 25;
        if (system) {
            if (!awaitMarker() || system->Populate(view.Get()) != S_OK)
                return 29;
            SetWindowTextW(top, L"LayerFS — Rename");
        }
        return 0;
    }

    // DefView first enumerates the empty local marker. Adding the controller
    // rows earlier causes Windows to reconcile both lists in a single UI
    // message. Pump only until SFVM_BACKGROUNDENUMDONE and populate once.
    bool awaitMarker() {
        const auto until = GetTickCount64() + 4000;
        for (;;) {
            const auto now = GetTickCount64();
            if (now >= until)
                return false;
            auto ready = system->Ready();
            if (ready != S_FALSE)
                return ready == S_OK;
            MSG msg{};
            if (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
                if (msg.message == WM_QUIT)
                    return false;
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            } else if (MsgWaitForMultipleObjectsEx(
                           0, nullptr, static_cast<DWORD>(std::min<ULONGLONG>(50, until - now)),
                           QS_ALLINPUT, MWMO_INPUTAVAILABLE) == WAIT_FAILED) {
                return false;
            }
        }
    }

    void dispatch(MSG& msg) {
        // DefView implements F2. Only its own edit control may confirm.
        if (system && owned(frame, msg.hwnd) && msg.message == WM_KEYDOWN &&
            msg.wParam == VK_RETURN) {
            if (uncertain)
                return;
            const auto result = system->Accept(view.Get(), &msg);
            const wchar_t* title = L"LayerFS — Name changed";
            if (result == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS))
                title = L"LayerFS — A sibling already has this name";
            else if (result == E_INVALIDARG)
                title = L"LayerFS — Choose another name in the same folder";
            else if (result != S_OK) {
                uncertain = true;
                title = L"LayerFS — Check the directory before making more changes";
            }
            SetWindowTextW(top, title);
            return;
        }
        if (!owned(frame, msg.hwnd) || view->TranslateAcceleratorW(&msg) != S_OK) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    int loop(HANDLE control) {
        // The controller keeps its private pipe open until the window closes.
        // Do not strand a foreground window when its owner disappears.
        MSG msg{};
        for (;;) {
            DWORD pending = 0;
            if (!PeekNamedPipe(control, nullptr, 0, nullptr, &pending, nullptr))
                return !uncertain && GetLastError() == ERROR_BROKEN_PIPE ? 0 : 26;
            if (pending)
                return 26;
            auto state =
                MsgWaitForMultipleObjectsEx(0, nullptr, 250, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            if (state == WAIT_FAILED)
                return 26;
            for (int i = 0; i < 64 && PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE); ++i) {
                if (msg.message == WM_QUIT)
                    return uncertain ? 26 : static_cast<int>(msg.wParam);
                dispatch(msg);
            }
        }
    }
};
