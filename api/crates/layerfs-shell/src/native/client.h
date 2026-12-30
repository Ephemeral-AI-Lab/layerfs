#pragma once
#include "channel.h"

// Exactly one directory lease for the lifetime of a view. The channel is never
// reconnected after losing the controller. Unconfirmed writes freeze the view.
class Client {
    bridge::Channel channel;
    uint64_t serial = 0;
    bool attached = false;
    bool uncertain = false;
    bool explorer = false, activated = false;

  public:
    ~Client() { close(); }
    bool attach(LPCWSTR id, CatalogBuilder& listing) {
        using namespace bridge;
        if (attached || !channel.open(id))
            return false;
        auto end = GetTickCount64() + 5000;
        for (;;) {
            Frame event{};
            auto now = GetTickCount64();
            if (now >= end || !channel.receive(event, static_cast<DWORD>(end - now)) ||
                !blank(event.to))
                return false;
            if (event.kind == Kind::Ready || event.kind == Kind::Desktop) {
                explorer = event.kind == Kind::Desktop;
                if (explorer && !desktop::inExplorer())
                    return false;
                if (event.serial != listing.entries.size() || !blank(event.from))
                    return false;
                attached = true;
                return true;
            }
            wchar_t name[256]{};
            if ((event.kind != Kind::File && event.kind != Kind::Directory) ||
                event.serial != listing.entries.size() + 1 || !decode(event.from, name) ||
                !listing.add(event.kind == Kind::Directory, name))
                return false;
        }
    }
    // A successful folder open or connection is not evidence of a usable view.
    // Confirm the first activation from the actual Cabinet window exactly once.
    bool activate(HWND frame) {
        if (!explorer || activated)
            return true;
        if (!attached)
            return false;
        bridge::Frame proof{1, bridge::Kind::Activated};
        if (!desktop::cabinet(frame) || !channel.send(proof, 500)) {
            attached = false;
            channel.close();
            return false;
        }
        activated = true;
        return true;
    }
    HRESULT submit(LPCWSTR before, LPCWSTR after) {
        using namespace bridge;
        if (!attached || (explorer && !activated) || serial == UINT64_MAX)
            return E_ABORT;
        Frame request{1, Kind::Rename, serial + 1};
        if (!before || !after || !encode(request.from, before) || !encode(request.to, after))
            return E_INVALIDARG;
        ++serial;
        Frame result{};
        auto start = GetTickCount64();
        bool sent = channel.send(request, 6000);
        auto elapsed = GetTickCount64() - start;
        if (sent && elapsed < 6000 && channel.receive(result, static_cast<DWORD>(6000 - elapsed)) &&
            result.serial == serial && blank(result.from) && blank(result.to)) {
            if (result.kind == Kind::Renamed)
                return S_OK;
            if (result.kind == Kind::Occupied)
                return HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS);
        }
        attached = false;
        channel.close();
        return E_ABORT;
    }
    // Even after a controller ACK, a rejected Shell completion must never
    // turn into a normal broker close. Keep the failure visible until dismissal.
    void unconfirmed() { uncertain = true; }
    void close() {
        if (!attached)
            return;
        attached = false;
        bridge::Frame closing{1, bridge::Kind::Close, serial};
        if (!uncertain && (!explorer || activated))
            channel.send(closing, 150);
        channel.close();
    }
};
