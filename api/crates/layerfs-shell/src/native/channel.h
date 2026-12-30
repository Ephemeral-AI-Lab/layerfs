#pragma once
#include "shared.h"
#include "desktop.h"
#include <aclapi.h>

// The Windows transport has no network listener and no routing or credential fields.
// A random, one-use marker selects a single foreground broker in this logon.
namespace bridge {
constexpr DWORD rights = FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES |
                         FILE_WRITE_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
struct Session {
    uintptr_t user[(sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE + sizeof(uintptr_t) - 1) /
                   sizeof(uintptr_t)]{};
    uintptr_t groups[(sizeof(TOKEN_GROUPS) + SECURITY_MAX_SID_SIZE + sizeof(uintptr_t) - 1) /
                     sizeof(uintptr_t)]{};
    DWORD
    acl[(sizeof(ACL) + sizeof(ACCESS_ALLOWED_ACE) + SECURITY_MAX_SID_SIZE + sizeof(DWORD) - 1) /
        sizeof(DWORD)]{};
    SECURITY_DESCRIPTOR descriptor{};
    ULONG session = 0;
    PSID owner = nullptr, logon = nullptr;

    // Both peers are ordinary medium-integrity processes. Test effective
    // membership as well as elevation type. Windows can keep the elevation
    // bit on a filtered default token with no enabled Administrators group.
    static bool ordinary(HANDLE tok) {
        BYTE administrators[SECURITY_MAX_SID_SIZE]{};
        DWORD size = sizeof(administrators), got = 0, ui = 0, filtered = 0;
        BOOL admin = TRUE;
        TOKEN_ELEVATION elevation{};
        TOKEN_ELEVATION_TYPE type{};
        if (!CreateWellKnownSid(WinBuiltinAdministratorsSid, nullptr, administrators, &size) ||
            !CheckTokenMembership(nullptr, administrators, &admin) || admin ||
            !GetTokenInformation(tok, TokenElevation, &elevation, sizeof(elevation), &got) ||
            !GetTokenInformation(tok, TokenElevationType, &type, sizeof(type), &got) ||
            type == TokenElevationTypeFull ||
            !GetTokenInformation(tok, TokenUIAccess, &ui, sizeof(ui), &got) || ui)
            return false;
        if (!elevation.TokenIsElevated)
            return true;
        return type == TokenElevationTypeDefault &&
               GetTokenInformation(tok, TokenHasRestrictions, &filtered, sizeof(filtered), &got) &&
               filtered == 1;
    }
    bool init() {
        HANDLE tok = GetCurrentProcessToken();
        DWORD got = 0;
        uintptr_t
            level[(sizeof(TOKEN_MANDATORY_LABEL) + SECURITY_MAX_SID_SIZE + sizeof(uintptr_t) - 1) /
                  sizeof(uintptr_t)]{};
        if (!ordinary(tok) || !GetTokenInformation(tok, TokenUser, user, sizeof(user), &got) ||
            !GetTokenInformation(tok, TokenLogonSid, groups, sizeof(groups), &got) ||
            !GetTokenInformation(tok, TokenSessionId, &session, sizeof(session), &got) ||
            !GetTokenInformation(tok, TokenIntegrityLevel, level, sizeof(level), &got))
            return false;
        const PSID integrity = reinterpret_cast<const TOKEN_MANDATORY_LABEL*>(level)->Label.Sid;
        if (!IsValidSid(integrity) || *GetSidSubAuthorityCount(integrity) != 1 ||
            *GetSidSubAuthority(integrity, 0) != SECURITY_MANDATORY_MEDIUM_RID)
            return false;
        auto list = reinterpret_cast<const TOKEN_GROUPS*>(groups);
        if (list->GroupCount != 1 ||
            (list->Groups[0].Attributes & SE_GROUP_LOGON_ID) != SE_GROUP_LOGON_ID)
            return false;
        logon = list->Groups[0].Sid;
        owner = reinterpret_cast<const TOKEN_USER*>(user)->User.Sid;
        auto allow = reinterpret_cast<PACL>(acl);
        return IsValidSid(logon) && IsValidSid(owner) &&
               InitializeAcl(allow, sizeof(acl), ACL_REVISION) &&
               AddAccessAllowedAce(allow, ACL_REVISION, rights, logon) &&
               InitializeSecurityDescriptor(&descriptor, SECURITY_DESCRIPTOR_REVISION) &&
               SetSecurityDescriptorOwner(&descriptor, owner, FALSE) &&
               SetSecurityDescriptorDacl(&descriptor, TRUE, allow, FALSE);
    }

    bool matches(HANDLE pipe) const {
        ULONG peer = 0;
        if (!GetNamedPipeServerSessionId(pipe, &peer) || peer != session)
            return false;
        PSID actual = nullptr;
        PACL granted = nullptr;
        PSECURITY_DESCRIPTOR security = nullptr;
        auto rc = GetSecurityInfo(pipe, SE_KERNEL_OBJECT,
                                  OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION, &actual,
                                  nullptr, &granted, nullptr, &security);
        if (rc != ERROR_SUCCESS)
            return false;
        void* item = nullptr;
        bool ok = actual && IsValidSid(actual) && EqualSid(owner, actual) && granted &&
                  IsValidAcl(granted) && granted->AceCount == 1 && GetAce(granted, 0, &item);
        if (ok) {
            auto a = static_cast<ACCESS_ALLOWED_ACE*>(item);
            ok = a->Header.AceType == ACCESS_ALLOWED_ACE_TYPE && a->Header.AceFlags == 0 &&
                 a->Mask == rights && IsValidSid(&a->SidStart) && EqualSid(&a->SidStart, logon);
        }
        LocalFree(security);
        return ok;
    }
};

// Exactly one complete frame per message. Sequence numbers identify replies
// on this connection. A broken link is terminal, including while publishing.
enum class Kind : uint32_t {
    File = 1,
    Directory,
    Ready,
    Rename,
    Renamed,
    Occupied,
    Unknown,
    Close,
    Desktop,
    Activated
};
struct Frame {
    uint32_t version = 1;
    Kind kind{};
    uint64_t serial = 0;
    char from[256]{};
    char to[256]{};
};
static_assert(sizeof(Frame) == 528);
inline bool encode(char (&bytes)[256], wstring_view name) {
    if (!leaf(name))
        return false;
    for (size_t i = 0; i < name.size(); ++i)
        bytes[i] = static_cast<char>(name[i]);
    bytes[name.size()] = 0;
    return true;
}
inline bool decode(const char (&bytes)[256], wchar_t (&target)[256]) {
    auto n = strnlen_s(bytes, sizeof(bytes));
    if (n >= sizeof(bytes))
        return false;
    for (size_t i = n; i < sizeof(bytes); ++i)
        if (bytes[i])
            return false;
    for (size_t i = 0; i < n; ++i)
        target[i] = static_cast<unsigned char>(bytes[i]);
    target[n] = 0;
    return leaf(target);
}
inline bool blank(const char (&bytes)[256]) {
    return std::all_of(std::begin(bytes), std::end(bytes), [](char c) { return !c; });
}

class Channel {
    Handle pipe;
    Handle event;
    HANDLE ownerInput = nullptr;
    bool path(wchar_t (&out)[100], LPCWSTR id) const {
        return id && validId(id) && swprintf_s(out, L"\\\\.\\pipe\\LayerFS.View.v1.%s", id) > 0;
    }
    bool finish(OVERLAPPED& async, DWORD expected, DWORD timeout) {
        // While a broker waits for the next action, also watch for controller
        // closure. This wait never submits a second connect, read or write.
        for (;;) {
            auto state =
                WaitForSingleObject(event.value, timeout == INFINITE && ownerInput ? 150 : timeout);
            if (state == WAIT_OBJECT_0) {
                DWORD done = 0;
                return GetOverlappedResult(pipe.value, &async, &done, FALSE) && done == expected;
            }
            if (state == WAIT_TIMEOUT && timeout == INFINITE && ownerInput) {
                DWORD pending = 0;
                if (PeekNamedPipe(ownerInput, nullptr, 0, nullptr, &pending, nullptr))
                    continue;
            }
            CancelIoEx(pipe.value, &async);
            DWORD ignored = 0;
            GetOverlappedResult(pipe.value, &async, &ignored, TRUE);
            return false;
        }
    }
    bool exchange(Frame& data, bool write, DWORD ms) {
        if (!pipe || !event || !ResetEvent(event.value))
            return false;
        OVERLAPPED op{};
        op.hEvent = event.value;
        DWORD count = 0;
        BOOL now = write ? WriteFile(pipe.value, &data, sizeof(data), &count, &op)
                         : ReadFile(pipe.value, &data, sizeof(data), &count, &op);
        if (!now && GetLastError() != ERROR_IO_PENDING)
            return false;
        return finish(op, sizeof(data), ms);
    }

  public:
    bool open(LPCWSTR id) {
        wchar_t name[100]{};
        Session me;
        if (pipe || !me.init() || !path(name, id))
            return false;
        event.reset(CreateEventW(nullptr, TRUE, FALSE, nullptr));
        pipe.reset(CreateFileW(name, rights, 0, nullptr, OPEN_EXISTING,
                               FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT |
                                   SECURITY_IDENTIFICATION | SECURITY_EFFECTIVE_ONLY,
                               nullptr));
        DWORD mode = PIPE_READMODE_MESSAGE;
        if (event && pipe && me.matches(pipe.value) &&
            SetNamedPipeHandleState(pipe.value, &mode, nullptr, nullptr))
            return true;
        pipe.reset();
        return false;
    }
    bool listen(LPCWSTR id, const Session& me, HANDLE input) {
        wchar_t name[100]{};
        if (pipe || !path(name, id))
            return false;
        SECURITY_ATTRIBUTES sa{sizeof(sa), const_cast<SECURITY_DESCRIPTOR*>(&me.descriptor), FALSE};
        ownerInput = input;
        event.reset(CreateEventW(nullptr, TRUE, FALSE, nullptr));
        pipe.reset(CreateNamedPipeW(
            name, PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 1,
            65536, 4096, 0, &sa));
        return event && pipe;
    }
    bool accept(const Session& me) {
        if (!event || !pipe || !ResetEvent(event.value))
            return false;
        OVERLAPPED op{};
        op.hEvent = event.value;
        if (!ConnectNamedPipe(pipe.value, &op)) {
            auto error = GetLastError();
            if (error == ERROR_IO_PENDING) {
                if (!finish(op, 0, INFINITE))
                    return false;
            } else if (error != ERROR_PIPE_CONNECTED)
                return false;
        }
        ULONG client = 0;
        return GetNamedPipeClientSessionId(pipe.value, &client) && client == me.session;
    }
    bool desktopPeer() const {
        ULONG client = 0;
        return pipe && GetNamedPipeClientProcessId(pipe.value, &client) && client &&
               client == desktop::shell();
    }
    bool send(Frame& frame, DWORD timeout = 4000) { return exchange(frame, true, timeout); }
    bool receive(Frame& result, DWORD timeout = 4000) {
        return exchange(result, false, timeout) && result.version == 1;
    }
    void close() { pipe.reset(); }
};
} // namespace bridge
