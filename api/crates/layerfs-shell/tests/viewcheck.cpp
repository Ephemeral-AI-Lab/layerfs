// Only this executable's own noninteractive windows receive test input.
#include "host.h"
#include "explorer.h"
#include <thread>
struct OwnModal {
    DWORD thread;
    std::atomic<bool> done{false};
    std::atomic<bool> canceled{false};
    std::thread watcher;
    OwnModal()
        : thread(GetCurrentThreadId()), watcher([this] {
              // A separate worker can dismiss only the first standard modal
              // owned by this probe's UI thread, even during a nested Shell loop.
              while (!done && !canceled) {
                  EnumThreadWindows(
                      thread,
                      [](HWND hwnd, LPARAM ref) -> BOOL {
                          auto* state = reinterpret_cast<OwnModal*>(ref);
                          DWORD pid = 0;
                          if (GetWindowThreadProcessId(hwnd, &pid) != state->thread ||
                              pid != GetCurrentProcessId())
                              return TRUE;
                          wchar_t name[80] = {};
                          if (GetClassNameW(hwnd, name, 80) && wcscmp(name, L"#32770") == 0 &&
                              (GetWindowLongPtrW(hwnd, GWL_STYLE) & WS_VISIBLE)) {
                              state->canceled = true;
                              PostMessageW(hwnd, WM_CLOSE, 0, 0);
                              return FALSE;
                          }
                          return TRUE;
                      },
                      reinterpret_cast<LPARAM>(this));
                  Sleep(55);
              }
          }) {}
    ~OwnModal() {
        done = true;
        watcher.join();
    }
};
static void pump(DWORD ms) {
    const auto end = GetTickCount64() + ms;
    do {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
            if (msg.message == WM_QUIT)
                return;
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if (GetTickCount64() >= end)
                return;
        }
        MsgWaitForMultipleObjectsEx(0, nullptr, 10, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    } while (GetTickCount64() < end);
}
static bool own(HWND host, HWND win) {
    if (!win || !IsChild(host, win))
        return false;
    DWORD pid = 0;
    return GetWindowThreadProcessId(win, &pid) == GetCurrentThreadId() &&
           pid == GetCurrentProcessId();
}
struct Edit {
    HWND host;
    const wchar_t* expected;
    HWND window;
    DWORD n;
    DWORD total = 0;
    DWORD edit = 0;
    DWORD rich = 0;
    DWORD direct = 0;
    DWORD list = 0;
    DWORD focus = 0;
};
static BOOL CALLBACK find_editor(HWND hwnd, LPARAM data) {
    auto* c = reinterpret_cast<Edit*>(data);
    if (!own(c->host, hwnd))
        return TRUE;
    wchar_t name[96] = {}, text[260] = {};
    if (!GetClassNameW(hwnd, name, 96))
        return TRUE;
    ++c->total;
    if (hwnd == GetFocus())
        ++c->focus;
    if (_wcsicmp(name, L"Edit") == 0)
        ++c->edit;
    if (_wcsnicmp(name, L"RichEdit", 8) == 0)
        ++c->rich;
    if (_wcsicmp(name, L"DirectUIHWND") == 0)
        ++c->direct;
    if (_wcsicmp(name, L"SysListView32") == 0)
        ++c->list;
    if (_wcsicmp(name, L"Edit") != 0 && _wcsnicmp(name, L"RichEdit", 8) != 0)
        return TRUE;
    if (!SendMessageW(hwnd, WM_GETTEXT, 260, reinterpret_cast<LPARAM>(text)) ||
        wcscmp(text, c->expected) != 0)
        return TRUE;
    c->window = hwnd;
    ++c->n;
    return TRUE;
}

static struct Scenario {
    std::vector<Entry> entries;
    wstring before, after, taken;
    bool useDefault = false, direct = false, registered = false;
    bool batch = false, reuse = false, hold = false, early = false;
    bool cancel = false, conflict = false, unknown = false;
    int picked = -1;
    bool read() {
        auto line = [](wstring& out) {
            char bytes[261]{};
            if (!fgets(bytes, sizeof(bytes), stdin))
                return false;
            out.clear();
            for (char c : bytes) {
                if (c == '\n')
                    return true;
                if (c < 32 || c > 126)
                    return false;
                out.push_back(c);
            }
            return false;
        };
        wstring action;
        if (!line(action) || !line(before) || !line(after) || !leaf(before) || !leaf(after) ||
            !_wcsicmp(before.c_str(), after.c_str()))
            return false;
        if (action.starts_with(L"direct-") || action.starts_with(L"registered-")) {
            direct = true;
            registered = action.starts_with(L"registered-");
            action.erase(0, registered ? 11 : 7);
        }
        if (action.starts_with(L"windows-")) {
            if (direct)
                return false;
            useDefault = true;
            action.erase(0, 8);
        }
        hold = action == L"hold";
        early = action == L"early";
        if (hold || early)
            action = L"rename";
        reuse = action == L"reuse";
        cancel = action == L"cancel";
        conflict = action == L"conflict";
        unknown = action == L"unknown";
        batch = action == L"batch";
        if (batch && (!line(taken) || !leaf(taken) || taken == after || taken == before))
            return false;
        if (!batch && !cancel && !conflict && !unknown && !reuse && action != L"rename")
            return false;
        wstring input;
        while (line(input)) {
            if (input == L".")
                return picked != -1;
            if (input.size() < 3 || (input[0] != L'D' && input[0] != L'F') || input[1] != L' ' ||
                !leaf(input.c_str() + 2))
                return false;
            Entry e;
            e.folder = input[0] == L'D';
            wcscpy_s(e.text, input.c_str() + 2);
            if (e.text == before) {
                if (picked != -1 || entries.size() >= size_t(INT_MAX))
                    return false;
                picked = int(entries.size());
            }
            entries.push_back(e);
        }
        return false;
    }
} sample;

#include "default_view.h"
#include "close.h"

struct Inspection {
    Host& window;
    HWND frame, top, list, status;
    explicit Inspection(Host& active)
        : window(active), frame(active.frame), top(active.top),
          list(FindWindowExW(frame, nullptr, WC_LISTVIEWW, nullptr)),
          status(FindWindowExW(frame, nullptr, WC_STATICW, nullptr)) {}
    bool key(HWND to, WORD k, LPARAM flags) {
        if (!Host::owned(frame, to) || GetFocus() != to)
            return false;
        if (!PostMessageW(to, WM_KEYDOWN, k, flags))
            return false;
        auto limit = GetTickCount64() + 500;
        while (GetTickCount64() < limit) {
            MSG key{};
            if (!PeekMessageW(&key, nullptr, 0, 0, PM_REMOVE))
                return false;
            bool sent = key.message == WM_KEYDOWN && key.hwnd == to && key.wParam == k &&
                        key.lParam == flags;
            if (key.message == WM_QUIT)
                return false;
            if (sample.direct) {
                TranslateMessage(&key);
                DispatchMessageW(&key);
            } else {
                window.dispatch(key);
            }
            if (sent) {
                pump(55);
                return true;
            }
        }
        return false;
    }
    // Check client geometry within this test process only. A noninteractive
    // window station cannot establish what is visible on a user's desktop.
    bool reachable(HWND target, POINT at) {
        if (!own(top, target))
            return false;
        for (auto child = target; child != top;) {
            auto parent = GetParent(child);
            if (!parent || (parent != top && !own(top, parent)))
                return false;
            RECT area{};
            if (!GetClientRect(child, &area) || !PtInRect(&area, at) || !IsWindowEnabled(child) ||
                !(GetWindowLongPtrW(child, GWL_STYLE) & WS_VISIBLE))
                return false;
            MapWindowPoints(child, parent, &at, 1);
            if (ChildWindowFromPointEx(parent, at,
                                       CWP_SKIPINVISIBLE | CWP_SKIPDISABLED |
                                           CWP_SKIPTRANSPARENT) != child)
                return false;
            child = parent;
        }
        RECT client{};
        return GetClientRect(top, &client) && PtInRect(&client, at);
    }
    bool click_row(int index) {
        RECT box{};
        if (!ListView_GetItemRect(list, index, &box, LVIR_LABEL))
            return false;
        POINT pt{box.left + 3, (box.top + box.bottom) / 2};
        LVHITTESTINFO hit{};
        hit.pt = pt;
        if (!reachable(list, pt) || ListView_HitTest(list, &hit) != index ||
            !(hit.flags & LVHT_ONITEMLABEL))
            return false;
        auto pos = MAKELPARAM(pt.x, pt.y);
        if (!PostMessageW(list, WM_LBUTTONDOWN, MK_LBUTTON, pos) ||
            !PostMessageW(list, WM_LBUTTONUP, 0, pos))
            return false;
        pump(85);
        return GetFocus() == list && ListView_GetSelectedCount(list) == 1 &&
               ListView_GetNextItem(list, -1, LVNI_SELECTED | LVNI_FOCUSED) == index;
    }
    bool label(LPCWSTR expected) {
        wchar_t text[260]{};
        return Host::owned(frame, status) && GetWindowTextW(status, text, 260) > 0 &&
               !wcscmp(text, expected);
    }
    bool displayed(int i, LPCWSTR expected) {
        wchar_t value[260]{};
        ListView_GetItemText(list, i, 0, value, 260);
        return !wcscmp(value, expected);
    }
    bool rows(bool changed) {
        if (!Host::owned(frame, list) ||
            size_t(ListView_GetItemCount(list)) != sample.entries.size())
            return false;
        auto images = ListView_GetImageList(list, LVSIL_SMALL);
        if (!images || ImageList_GetImageCount(images) != 2)
            return false;
        for (int j = 0; j < ListView_GetItemCount(list); ++j) {
            wchar_t type[20]{};
            ListView_GetItemText(list, j, 1, type, 20);
            LVITEMW row{};
            row.mask = LVIF_IMAGE;
            row.iItem = j;
            const auto directory = sample.entries[j].folder;
            if (wcscmp(type, directory ? L"Folder" : L"File") || !ListView_GetItem(list, &row) ||
                row.iImage != (directory ? 1 : 0))
                return false;
            if (!displayed(j, (changed && j == sample.picked) ? sample.after.c_str()
                                                              : sample.entries[j].text))
                return false;
        }
        return true;
    }
    bool enter(LPCWSTR text, bool dismiss, LPCWSTR message, bool committed) {
        if (!key(list, VK_F2, 0x3c0001))
            return false;
        Edit edit{top, sample.before.c_str(), nullptr, 0};
        EnumChildWindows(frame, find_editor, reinterpret_cast<LPARAM>(&edit));
        if (edit.n != 1 || !own(frame, edit.window) || GetFocus() != edit.window)
            return false;
        if (!reachable(edit.window, {4, 4}))
            return false;
        RECT labelBox{}, typeBox{}, control{}, content{};
        if (!ListView_GetItemRect(list, sample.picked, &labelBox, LVIR_LABEL) ||
            !ListView_GetSubItemRect(list, sample.picked, 1, LVIR_BOUNDS, &typeBox) ||
            !GetWindowRect(edit.window, &control))
            return false;
        MapWindowPoints(nullptr, list, reinterpret_cast<POINT*>(&control), 2);
        SendMessageW(edit.window, EM_GETRECT, 0, reinterpret_cast<LPARAM>(&content));
        if (content.right - content.left < 120 || content.bottom <= content.top ||
            control.left > labelBox.left || control.right > typeBox.left ||
            control.top > labelBox.top || control.bottom < labelBox.bottom)
            return false;
        DWORD start = 9, end = 0;
        SendMessageW(edit.window, EM_GETSEL, reinterpret_cast<WPARAM>(&start),
                     reinterpret_cast<LPARAM>(&end));
        auto dot = sample.before.rfind(L'.');
        auto expected = (dot == wstring::npos || !dot || sample.entries[sample.picked].folder)
                            ? sample.before.size()
                            : dot;
        if (start || end != expected)
            return false;
        // Duplicate key-down messages cannot submit. Type only the base name when the suffix is
        // unchanged.
        if (!key(edit.window, VK_RETURN, 0x401c0001) || !own(frame, edit.window))
            return false;
        auto input = wstring_view(text);
        if (text == sample.after && expected < sample.before.size() &&
            input.ends_with(wstring_view(sample.before).substr(expected))) {
            input.remove_suffix(sample.before.size() - expected);
            fprintf(stderr, "base_only=1 ");
        } else {
            SendMessageW(edit.window, EM_SETSEL, 0, -1);
        }
        for (auto ch : input) {
            if (!Host::owned(frame, edit.window) || GetFocus() != edit.window)
                return false;
            SendMessageW(edit.window, WM_CHAR, ch, 1);
        }
        wchar_t typed[260]{};
        if (!GetWindowTextW(edit.window, typed, 260) || wcscmp(typed, text))
            return false;
        if (!key(edit.window, dismiss ? VK_ESCAPE : VK_RETURN, dismiss ? 0x10001 : 0x1c0001))
            return false;
        bool ok =
            !own(frame, edit.window) && GetFocus() == list && rows(committed) && label(message);
        if (!ok)
            fprintf(stderr, "editclosed=%d listfocus=%d displayed=%d label=%d ",
                    int(!own(frame, edit.window)), int(GetFocus() == list), int(rows(committed)),
                    int(label(message)));
        return ok;
    }
    // First -> temp -> first, followed by sibling -> temp. An ID captured
    // at the first stop must not identify its new owner, even for the same type.
    bool reuse_name() {
        if (sample.picked != 0 || sample.entries.size() != 2 ||
            sample.entries[0].folder != sample.entries[1].folder)
            return false;
        auto& folder = window.folder;
        auto& view = window.view;
        PITEMID_CHILD stale = nullptr;
        if (folder->ParseDisplayName(frame, nullptr, sample.after.data(), nullptr, &stale,
                                     nullptr) != S_OK ||
            !stale)
            return false;
        const auto original = sample.before;
        const auto intermediate = sample.after;
        sample.before = intermediate;
        sample.after = original;
        if (!enter(original.c_str(), false, L"Name changed.", true))
            return false;
        sample.picked = 1;
        sample.before = sample.entries[1].text;
        sample.after = intermediate;
        PITEMID_CHILD second = nullptr;
        if (folder->ParseDisplayName(frame, nullptr, sample.before.data(), nullptr, &second,
                                     nullptr) != S_OK ||
            !second)
            return false;
        auto selected = view->SelectItem(second, SVSI_SELECT | SVSI_FOCUSED | SVSI_ENSUREVISIBLE |
                                                     SVSI_DESELECTOTHERS);
        CoTaskMemFree(second);
        if (FAILED(selected) || !enter(intermediate.c_str(), false, L"Name changed.", true))
            return false;
        SFGAOF flags = SFGAO_CANRENAME;
        PCUITEMID_CHILD before = stale;
        PITEMID_CHILD current = nullptr;
        if (folder->ParseDisplayName(frame, nullptr, sample.after.data(), nullptr, &current,
                                     nullptr) != S_OK ||
            !current)
            return false;
        auto comparison = folder->CompareIDs(0, stale, current);
        bool ok = SUCCEEDED(comparison) && HRESULT_CODE(comparison) != 0 &&
                  FAILED(view->SelectItem(stale, SVSI_SELECT | SVSI_FOCUSED)) &&
                  SUCCEEDED(folder->GetAttributesOf(1, &before, &flags)) &&
                  !(flags & SFGAO_CANRENAME) &&
                  SUCCEEDED(view->SelectItem(current, SVSI_SELECT | SVSI_FOCUSED));
        CoTaskMemFree(current);
        CoTaskMemFree(stale);
        if (ok)
            fprintf(stderr, "stale_rejected=1 ");
        return ok;
    }
    int run() {
        OwnModal guard;
        if (!own(top, frame) || !own(frame, list) || !own(frame, status))
            return 100;
        if (!SetWindowPos(top, nullptr, 0, 0, 655, 438, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE))
            return 126;
        SetActiveWindow(top);
        SetFocus(top);
        pump(85);
        if (!rows(false))
            return 101;
        auto& view = window.view;
        auto& folder = window.folder;
        if (sample.direct) {
            if (GetFocus() != list || ListView_GetSelectedCount(list) ||
                ListView_GetNextItem(list, -1, LVNI_FOCUSED) != 0 || sample.picked != 0)
                return 137;
            if (!key(list, VK_F2, 0x3c0001) || FindWindowExW(frame, nullptr, WC_EDITW, nullptr))
                return 138;
            if (!key(list, VK_SPACE, 0x390001) || ListView_GetSelectedCount(list) != 1)
                return 139;
            if (!enter(L"keep", true, L"Rename canceled.", false))
                return 133;
            fprintf(stderr, "direct=1 focus=1 empty_f2=0 space=1 cancel=1 ");
        }
        PITEMID_CHILD old = nullptr;
        ULONG props = SFGAO_CANRENAME | SFGAO_FOLDER;
        if (FAILED(folder->ParseDisplayName(frame, nullptr, sample.before.data(), nullptr, &old,
                                            &props)) ||
            !old)
            return 102;
        if (!(props & SFGAO_CANRENAME) ||
            bool(props & SFGAO_FOLDER) != sample.entries[sample.picked].folder)
            return 103;
        auto bogus = ILCloneChild(old);
        if (!bogus)
            return 104;
        reinterpret_cast<BYTE*>(bogus)[6] ^= 1;
        PCUITEMID_CHILD test = bogus;
        SFGAOF flags = SFGAO_CANRENAME;
        if (SUCCEEDED(folder->GetAttributesOf(1, &test, &flags)) ||
            SUCCEEDED(view->SelectItem(bogus, SVSI_SELECT | SVSI_FOCUSED)))
            return 105;
        CoTaskMemFree(bogus);
        if (!click_row(sample.picked))
            return 127;
        if (FAILED(view->SelectItem(old, SVSI_SELECT | SVSI_FOCUSED | SVSI_ENSUREVISIBLE |
                                             SVSI_DESELECTOTHERS)))
            return 106;
        pump(40);
        if (GetFocus() != list)
            return 107;
        if (sample.hold || sample.early) {
            CoTaskMemFree(old);
            CloseCheck proof{window};
            if (!key(list, VK_F2, 0x3c0001))
                return 140;
            auto entry = FindWindowExW(frame, nullptr, WC_EDITW, nullptr);
            if (!own(frame, entry) || GetFocus() != entry ||
                !SetWindowTextW(entry, sample.after.c_str()))
                return 141;
            if (sample.early && !SetWindowSubclass(status, CloseCheck::closeUponLabel, 1,
                                                   reinterpret_cast<DWORD_PTR>(&proof)))
                return 142;
            if (!key(entry, VK_RETURN, 0x1c0001))
                return 143;
            if (!sample.early && (!rows(true) || !label(L"Name changed.")))
                return 144;
            if (!proof.confirm(sample.early) || guard.canceled)
                return 145;
            fprintf(stderr, "retained=1 nested=%d ", int(sample.early));
            return 0;
        }
        if (sample.batch) {
            if (!key(list, VK_F2, 0x403c0001) || GetFocus() != list ||
                FindWindowExW(frame, nullptr, WC_EDITW, nullptr))
                return 128;
            if (!key(list, VK_F2, 0x003c0001))
                return 129;
            auto editing = FindWindowExW(frame, nullptr, WC_EDITW, nullptr);
            if (!own(frame, editing) || GetFocus() != editing)
                return 130;
            SetFocus(top);
            pump(40);
            if (own(frame, editing) || GetFocus() != list || !rows(false))
                return 131;
            fprintf(stderr, "blur=1 ");
            auto invalid = L"Choose another name in the same folder.";
            if (!enter(L"leave-unchanged", true, L"Rename canceled.", false))
                return 111;
            if (!enter(L"bad\\leaf", false, invalid, false))
                return 112;
            if (!enter(L".nfs.12345678.90Af", false, invalid, false))
                return 113;
            if (!enter(L"CON.txt", false, invalid, false))
                return 114;
            if (!enter(L"bad.", false, invalid, false) ||
                !enter(wstring(256, L'x').c_str(), false, invalid, false))
                return 132;
            if (!enter(sample.taken.c_str(), false, L"A sibling already has this name.", false))
                return 115;
        }
        const bool accept = !sample.cancel && !sample.conflict && !sample.unknown;
        auto statusText =
            sample.cancel ? L"Rename canceled."
            : sample.unknown
                ? L"Rename unconfirmed. Check the directory before making more changes."
            : sample.conflict ? L"A sibling already has this name."
                              : L"Name changed.";
        if (!enter(sample.after.c_str(), sample.cancel, statusText, accept))
            return 116;
        if (sample.unknown) {
            if (!key(list, VK_F2, 0x3c0001) || GetFocus() != list ||
                FindWindowExW(frame, nullptr, WC_EDITW, nullptr))
                return 117;
        }
        if (accept && SUCCEEDED(view->SelectItem(old, SVSI_SELECT | SVSI_FOCUSED)))
            return 118;
        CoTaskMemFree(old);
        if (sample.reuse && !reuse_name())
            return 125;
        if (FAILED(view->Refresh()) || !rows(accept) || guard.canceled)
            return 119;
        fprintf(stderr, "browser=1 f2=1 foreign=1 modal=0 checked=1 click=1 resized=1 ");
        return 0;
    }
};
int run() {
    wchar_t marker[MAX_PATH]{};
    char raw[4 * MAX_PATH]{};
    if (!std::fgets(raw, sizeof(raw), stdin))
        return 98;
    auto end = strchr(raw, '\n');
    if (!end)
        return 98;
    *end = 0;
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, raw, -1, marker, MAX_PATH) ||
        !sample.read())
        return 99;
    if (sample.registered) {
        ACTCTX_SECTION_KEYED_DATA key{};
        key.cbSize = sizeof(key);
        if (FindActCtxSectionGuid(0, nullptr, ACTIVATION_CONTEXT_SECTION_COM_SERVER_REDIRECTION,
                                  &kFolder, &key) ||
            GetModuleHandleW(L"LayerFSView.dll") || !route::registered())
            return 134;
    }
    Host host;
    auto code = host.open(marker, sample.useDefault);
    if (code)
        return code;
    if (sample.registered) {
        if (!route::bound(host.folder.Get(), host.root) || !route::registered())
            return 135;
        fprintf(stderr, "registered=1 explicit=1 private_mapping=0 ");
    }
    if (sample.useDefault)
        return DefaultChecks(host).run();
    Inspection controls(host);
    return controls.run();
}
// Standalone association probe for an empty test marker. No window, broker,
// registration change or manual COM creation. An ordinary folder is a failure.
static int checkBinding() {
    ACTCTX_SECTION_KEYED_DATA key{};
    key.cbSize = sizeof(key);
    bridge::Session session;
    if (!session.init() || GetModuleHandleW(L"LayerFSView.dll") ||
        FindActCtxSectionGuid(0, nullptr, ACTIVATION_CONTEXT_SECTION_COM_SERVER_REDIRECTION,
                              &kFolder, &key))
        return 134;
    if (!route::registered())
        return 12;
    char raw[4 * MAX_PATH]{};
    if (!std::fgets(raw, sizeof(raw), stdin))
        return 10;
    auto end = std::strchr(raw, '\n');
    if (!end)
        return 10;
    *end = 0;
    wchar_t marker[MAX_PATH]{};
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, raw, -1, marker, MAX_PATH))
        return 10;
    return route::bind(marker) ? 0 : 13;
}
int wmain(int argc, wchar_t** argv) {
    DWORD session = ~0u;
    if (!ProcessIdToSessionId(GetCurrentProcessId(), &session) || session != 0)
        return 120;
    if (argc == 2 && wstring_view(argv[1]) == L"--session-zero")
        return desktop::shell() ? 136 : 0;
    const bool probe = argc == 2 && wstring_view(argv[1]) == L"--binding";
    if (argc != 1 && !probe)
        return 64;
    if (FAILED(OleInitialize(nullptr)))
        return 121;
    int status = 122;
    try {
        status = probe ? checkBinding() : run();
    } catch (...) {
        status = 123;
    }
    OleUninitialize();
    fprintf(stderr, "view=%d ", status);
    return status;
}
