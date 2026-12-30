// Only this executable's own noninteractive windows receive test input.
#include "host.h"
#include "unc.h"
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
static struct Scenario {
    std::vector<Entry> entries;
    wstring before, after, taken;
    bool useDefault = false, registered = false;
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
        if (action.starts_with(L"registered-")) {
            registered = true;
            action.erase(0, 11);
        } else if (action.starts_with(L"windows-")) {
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
    HWND begin() {
        SetFocus(list);
        auto edit = ListView_EditLabel(list, sample.picked);
        wchar_t original[260]{};
        if (!own(list, edit) || ListView_GetEditControl(list) != edit || GetFocus() != edit ||
            !reachable(edit, {4, 4}) || !GetWindowTextW(edit, original, 260) ||
            sample.before != original)
            return nullptr;
        return edit;
    }
    bool fill(HWND edit, LPCWSTR text) {
        wchar_t value[260]{};
        return edit && SetWindowTextW(edit, text) && GetWindowTextW(edit, value, 260) &&
               !wcscmp(value, text);
    }
    // Exercise the control's completion contract directly. Only the native
    // list would apply a TRUE reply, so read back from the folder independently.
    bool complete(HWND edit, bool committed) {
        wchar_t buffer[260]{};
        if (!own(list, edit) || edit != ListView_GetEditControl(list) ||
            !GetWindowTextW(edit, buffer, 260))
            return false;
        NMLVDISPINFOW end{};
        end.hdr = {list, static_cast<UINT_PTR>(GetDlgCtrlID(list)), LVN_ENDLABELEDITW};
        end.item.mask = LVIF_TEXT;
        end.item.iItem = sample.picked;
        end.item.pszText = buffer;
        auto accepted =
            SendMessageW(frame, WM_NOTIFY, end.hdr.idFrom, reinterpret_cast<LPARAM>(&end));
        if (accepted != (committed ? TRUE : FALSE))
            return false;
        if (!own(top, frame))
            return sample.early;
        ListView_CancelEditLabel(list);
        if (committed) {
            PITEMID_CHILD id = nullptr;
            if (window.folder->ParseDisplayName(frame, nullptr, buffer, nullptr, &id, nullptr) !=
                    S_OK ||
                !id)
                return false;
            const auto flags = SVSI_SELECT | SVSI_FOCUSED | SVSI_DESELECTOTHERS;
            bool current = window.view->SelectItem(id, flags) == S_OK &&
                           window.view->Refresh() == S_OK &&
                           window.view->SelectItem(id, flags) == S_OK;
            CoTaskMemFree(id);
            if (!current)
                return false;
        }
        return true;
    }
    bool editLabel(LPCWSTR text, bool dismiss, LPCWSTR message, bool committed) {
        auto edit = begin();
        if (!fill(edit, text))
            return false;
        if (dismiss)
            ListView_CancelEditLabel(list);
        else if (!complete(edit, committed))
            return false;
        SetFocus(list);
        pump(45);
        bool ok = !ListView_GetEditControl(list) && !own(list, edit) && GetFocus() == list &&
                  rows(committed) && label(message);
        if (!ok)
            fprintf(stderr, "editclosed=%d listfocus=%d displayed=%d label=%d ",
                    int(!own(list, edit)), int(GetFocus() == list), int(rows(committed)),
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
        if (!editLabel(original.c_str(), false, L"Name changed.", true))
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
        if (FAILED(selected) || !editLabel(intermediate.c_str(), false, L"Name changed.", true))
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
        if (GetFocus() != list || ListView_GetSelectedCount(list) || ListView_GetEditControl(list))
            return 137;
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
            auto entry = begin();
            if (!fill(entry, sample.after.c_str()))
                return 141;
            if (sample.early && !SetWindowSubclass(status, CloseCheck::closeUponLabel, 1,
                                                   reinterpret_cast<DWORD_PTR>(&proof)))
                return 142;
            if (!complete(entry, !sample.early))
                return 143;
            pump(45);
            if (!sample.early && (!rows(true) || !label(L"Name changed."))) {
                fprintf(stderr, "updated=%d accepted=%d canceled=%d editor=%d ", int(rows(true)),
                        int(label(L"Name changed.")), int(label(L"Rename canceled.")),
                        int(own(list, entry)));
                return 144;
            }
            if (!proof.confirm(sample.early) || guard.canceled)
                return 145;
            fprintf(stderr, "retained=1 nested=%d ", int(sample.early));
            return 0;
        }
        if (sample.batch) {
            auto edit = begin();
            if (!fill(edit, L"resize-cancels") ||
                !SetWindowPos(top, nullptr, 0, 0, 673, 442,
                              SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE))
                return 130;
            pump(40);
            if (own(list, edit) || ListView_GetEditControl(list) || !rows(false))
                return 131;
            edit = begin();
            if (!fill(edit, L"abandon"))
                return 151;
            SetFocus(list);
            pump(40);
            if (own(list, edit) || !rows(false) || !label(L"Rename canceled."))
                return 152;
            fprintf(stderr, "resize_cancel=1 blur=1 ");
            auto invalid = L"Choose another name in the same folder.";
            if (!editLabel(L"leave-unchanged", true, L"Rename canceled.", false))
                return 111;
            if (!editLabel(L"bad\\leaf", false, invalid, false))
                return 112;
            if (!editLabel(L".nfs.12345678.90Af", false, invalid, false))
                return 113;
            if (!editLabel(L"CON.txt", false, invalid, false))
                return 114;
            if (!editLabel(L"bad.", false, invalid, false) ||
                !editLabel(wstring(256, L'x').c_str(), false, invalid, false))
                return 132;
            if (!editLabel(sample.taken.c_str(), false, L"A sibling already has this name.", false))
                return 115;
        }
        const bool accept = !sample.cancel && !sample.conflict && !sample.unknown;
        auto statusText =
            sample.cancel ? L"Rename canceled."
            : sample.unknown
                ? L"Rename unconfirmed. Check the directory before making more changes."
            : sample.conflict ? L"A sibling already has this name."
                              : L"Name changed.";
        if (!editLabel(sample.after.c_str(), sample.cancel, statusText, accept))
            return 116;
        if (sample.unknown) {
            PCUITEMID_CHILD revoked = old;
            SFGAOF remaining = SFGAO_CANRENAME;
            if (folder->GetAttributesOf(1, &revoked, &remaining) != S_OK ||
                (remaining & SFGAO_CANRENAME) || ListView_EditLabel(list, sample.picked) ||
                ListView_GetEditControl(list))
                return 117;
        }
        if (accept && SUCCEEDED(view->SelectItem(old, SVSI_SELECT | SVSI_FOCUSED)))
            return 118;
        CoTaskMemFree(old);
        if (sample.reuse && !reuse_name())
            return 125;
        if (FAILED(view->Refresh()) || !rows(accept) || guard.canceled)
            return 119;
        fprintf(
            stderr,
            "browser=1 label=1 foreign=1 modal=0 checked=1 click=1 resized=1 initial_selected=0 ");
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
// The marker must bind to the registered class. A live UNC offer must
// bind to the ordinary filesystem folder without that registration.
static int checkBinding(bool unc) {
    ACTCTX_SECTION_KEYED_DATA key{};
    key.cbSize = sizeof(key);
    bridge::Session session;
    if (!session.init() || GetModuleHandleW(L"LayerFSView.dll") ||
        FindActCtxSectionGuid(0, nullptr, ACTIVATION_CONTEXT_SECTION_COM_SERVER_REDIRECTION,
                              &kFolder, &key))
        return 134;
    if (!unc && !route::registered())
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
    if (unc)
        return route::unc::bind(marker) ? 0 : 13;
    return route::bind(marker) ? 0 : 13;
}
int wmain(int argc, wchar_t** argv) {
    DWORD session = ~0u;
    if (!ProcessIdToSessionId(GetCurrentProcessId(), &session) || session != 0)
        return 120;
    if (argc == 2 && wstring_view(argv[1]) == L"--session-zero")
        return desktop::shell() ? 136 : 0;
    const bool probe = argc == 2 && wstring_view(argv[1]) == L"--binding";
    const bool unc = argc == 2 && wstring_view(argv[1]) == L"--unc-binding";
    if (argc != 1 && !probe && !unc)
        return 64;
    if (FAILED(OleInitialize(nullptr)))
        return 121;
    int status = 122;
    try {
        status = (probe || unc) ? checkBinding(unc) : run();
    } catch (...) {
        status = 123;
    }
    OleUninitialize();
    fprintf(stderr, "view=%d ", status);
    return status;
}
