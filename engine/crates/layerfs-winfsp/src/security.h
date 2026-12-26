// Windows DACL binding. Include after Node, Volume and invoke. The stored
// descriptor is Windows-generated UTF-16 SDDL, never raw pointers or offsets.
#define ACL_PARTS (OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION)
#define ACL_CAPACITY 65536

static NTSTATUS load_acl(FSP_FILE_SYSTEM *fs, Node *node, PWSTR child,
    PSECURITY_DESCRIPTOR *out)
{
    *out = NULL;
    PWSTR text = calloc(1, ACL_CAPACITY + sizeof(WCHAR));
    if (!text)
        return STATUS_INSUFFICIENT_RESOURCES;
    Call c = {0};
    if (node)
        c.node = *node;
    c.path = child;
    c.buffer = text;
    c.length = ACL_CAPACITY;
    NTSTATUS status = invoke(fs, child ? 20 : 19, &c);
    if (NT_SUCCESS(status) && c.transferred &&
        (wcslen(text) * sizeof(WCHAR) != c.transferred ||
         !ConvertStringSecurityDescriptorToSecurityDescriptorW(text, SDDL_REVISION_1, out, NULL)))
        status = STATUS_INVALID_SECURITY_DESCR;
    free(text);
    return status;
}

// Reject unsupported semantics before publication. Do not turn a NULL DACL,
// audit rule, unknown ACE or a grant to Everyone into apparent success.
static NTSTATUS encode_acl(PSECURITY_DESCRIPTOR sd, PWSTR *text, ULONG *length, UINT32 *mode)
{
    PSID owner, group;
    PACL acl;
    BOOL present, ignored;
    if (!sd || !IsValidSecurityDescriptor(sd) ||
        !GetSecurityDescriptorOwner(sd, &owner, &ignored) || !owner ||
        !GetSecurityDescriptorGroup(sd, &group, &ignored) || !group ||
        !GetSecurityDescriptorDacl(sd, &present, &acl, &ignored) ||
        !present || !acl || !IsValidAcl(acl))
        return STATUS_ACCESS_DENIED;
    *mode = 3;
    for (DWORD i = 0; i < acl->AceCount; i++) {
        ACCESS_ALLOWED_ACE *ace;
        if (!GetAce(acl, i, (PVOID *)&ace) ||
            (ace->Header.AceType != ACCESS_ALLOWED_ACE_TYPE && ace->Header.AceType != ACCESS_DENIED_ACE_TYPE))
            return STATUS_NOT_SUPPORTED;
        if (ace->Header.AceType != ACCESS_ALLOWED_ACE_TYPE)
            continue;
        if (IsWellKnownSid(&ace->SidStart, WinWorldSid) ||
            IsWellKnownSid(&ace->SidStart, WinAnonymousSid))
            return STATUS_ACCESS_DENIED;
        if (acl->AceCount == 1 && !ace->Header.AceFlags && EqualSid(owner, &ace->SidStart)) {
            if (ace->Mask == FILE_ALL_ACCESS)
                *mode = 2;
            if (ace->Mask == FILE_GENERIC_READ)
                *mode = 0;
            if (ace->Mask == (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE))
                *mode = 1;
        }
    }
    if (!ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1,
        ACL_PARTS, text, NULL))
        return STATUS_INVALID_SECURITY_DESCR;
    *length = (ULONG)(wcslen(*text) * sizeof(WCHAR));
    if (*length > ACL_CAPACITY) {
        LocalFree(*text);
        *text = NULL;
        return STATUS_INVALID_SECURITY_DESCR;
    }
    return STATUS_SUCCESS;
}


// The private control endpoint issues links outside an I/O request.
// Evaluate the host user's DACL too, without using any other user's token.
BOOLEAN lfs_authorize(PCWSTR text, BOOLEAN directory)
{
    PSECURITY_DESCRIPTOR sd;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(text, SDDL_REVISION_1, &sd, NULL))
        return FALSE;
    GENERIC_MAPPING mapping = {FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_GENERIC_EXECUTE, FILE_ALL_ACCESS};
    HANDLE process, token;
    BOOL allowed = FALSE;
    if (OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &process)) {
        if (DuplicateToken(process, SecurityImpersonation, &token)) {
            PRIVILEGE_SET privileges;
            DWORD size = sizeof(privileges), granted;
            if (!AccessCheck(sd, token, directory ? FILE_ADD_FILE : FILE_READ_ATTRIBUTES,
                &mapping, &privileges, &size, &granted, &allowed))
                allowed = FALSE;
            CloseHandle(token);
        }
        CloseHandle(process);
    }
    LocalFree(sd);
    return !!allowed;
}

static PSECURITY_DESCRIPTOR default_acl(Volume *v, Node *node)
{
    BOOLEAN attrs = !node->directory && (node->mode & 0777) == 0444;
    return ((node->mode & 0200) || attrs) ? v->security :
        ((node->mode & 0100) ? v->traverse : v->read);
}

static NTSTATUS descriptor_for(FSP_FILE_SYSTEM *fs, Node *node, PSECURITY_DESCRIPTOR out, SIZE_T *size)
{
    if (!size)
        return STATUS_SUCCESS;
    PSECURITY_DESCRIPTOR stored;
    NTSTATUS status = load_acl(fs, node, NULL, &stored);
    if (!NT_SUCCESS(status))
        return status;
    PSECURITY_DESCRIPTOR sd = stored ? stored : default_acl(fs->UserContext, node);
    SIZE_T capacity = *size;
    *size = GetSecurityDescriptorLength(sd);
    if (capacity < *size)
        status = STATUS_BUFFER_OVERFLOW;
    else if (out)
        memcpy(out, sd, *size);
    LocalFree(stored);
    return status;
}

static NTSTATUS security(FSP_FILE_SYSTEM *fs, PVOID file, PSECURITY_DESCRIPTOR out, SIZE_T *size)
{
    Call c = {0};
    c.node = *(Node *)file;
    NTSTATUS status = invoke(fs, 5, &c);
    return NT_SUCCESS(status) ? descriptor_for(fs, &c.node, out, size) : status;
}

static NTSTATUS set_security(FSP_FILE_SYSTEM *fs, PVOID file, SECURITY_INFORMATION requested,
    PSECURITY_DESCRIPTOR change)
{
    // This route persists DACLs only. Even an empty SACL or a change to
    // its inheritance is an audit operation. Refuse the whole request.
    if (!(requested & DACL_SECURITY_INFORMATION) ||
        (requested & ~(ACL_PARTS | PROTECTED_DACL_SECURITY_INFORMATION |
            UNPROTECTED_DACL_SECURITY_INFORMATION)))
        return STATUS_ACCESS_DENIED;
    Call c = {0};
    c.node = *(Node *)file;
    NTSTATUS status = invoke(fs, 5, &c);
    if (!NT_SUCCESS(status))
        return status;
    PSECURITY_DESCRIPTOR stored, updated;
    status = load_acl(fs, &c.node, NULL, &stored);
    if (!NT_SUCCESS(status))
        return status;
    PSECURITY_DESCRIPTOR current = stored ? stored : default_acl(fs->UserContext, &c.node);
    PSID owner, supplied;
    BOOL ignored;
    if (!change || !IsValidSecurityDescriptor(change) ||
        ((requested & OWNER_SECURITY_INFORMATION) &&
            (!GetSecurityDescriptorOwner(current,&owner,&ignored) ||
             !GetSecurityDescriptorOwner(change,&supplied,&ignored) || !supplied || !EqualSid(owner,supplied))) ||
        ((requested & GROUP_SECURITY_INFORMATION) &&
            (!GetSecurityDescriptorGroup(current,&owner,&ignored) ||
             !GetSecurityDescriptorGroup(change,&supplied,&ignored) || !supplied || !EqualSid(owner,supplied)))) {
        LocalFree(stored);
        return STATUS_ACCESS_DENIED;
    }
    status = FspSetSecurityDescriptor(current,
        requested & (DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION |
            UNPROTECTED_DACL_SECURITY_INFORMATION), change, &updated);
    LocalFree(stored);
    if (!NT_SUCCESS(status))
        return status;
    PWSTR text = NULL;
    status = encode_acl(updated, &text, &c.length, &c.flags);
    FspDeleteSecurityDescriptor(updated, FspSetSecurityDescriptor);
    if (NT_SUCCESS(status)) {
        c.buffer = text;
        status = invoke(fs, 18, &c);
    }
    LocalFree(text);
    return status;
}

// Use the SDK's checked creator descriptor for an explicit request. For
// inheritance use the actual request token and Windows' auto-inherit rules,
// including object/container flags, no-propagate and creator substitution.
static NTSTATUS child_acl(FSP_FILE_SYSTEM *fs, PWSTR path, BOOLEAN directory,
    PSECURITY_DESCRIPTOR descriptor, PWSTR *text, ULONG *length)
{
    FSP_FSCTL_TRANSACT_REQ *req = FspFileSystemGetOperationContext()->Request;
    UINT32 mode;
    FSP_FSCTL_TRANSACT_BUF field = req->Req.Create.SecurityDescriptor;
    if (field.Size) {
        // The SDK merges the supplied descriptor with the parent's before
        // calling Create. That can lose an explicit NULL SACL. Check the
        // original self-relative header too, without following any offset.
        SECURITY_DESCRIPTOR_RELATIVE original;
        size_t end = offsetof(FSP_FSCTL_TRANSACT_REQ, Buffer) + field.Offset + field.Size;
        if (field.Size < sizeof original || end > req->Size ||
            req->Size > FSP_FSCTL_TRANSACT_REQ_SIZEMAX)
            return STATUS_INVALID_SECURITY_DESCR;
        memcpy(&original, req->Buffer + field.Offset, sizeof original);
        if (!(original.Control & SE_SELF_RELATIVE) || original.Sacl ||
            (original.Control & (SE_SACL_PRESENT | SE_SACL_DEFAULTED | SE_SACL_PROTECTED |
                SE_SACL_AUTO_INHERIT_REQ | SE_SACL_AUTO_INHERITED)))
            return STATUS_ACCESS_DENIED;
        PACL audit;
        BOOL present, ignored;
        if (!descriptor || !IsValidSecurityDescriptor(descriptor) ||
            !GetSecurityDescriptorSacl(descriptor, &present, &audit, &ignored) || present)
            return STATUS_ACCESS_DENIED;
        return encode_acl(descriptor, text, length, &mode);
    }
    PSECURITY_DESCRIPTOR parent = NULL, created = NULL;
    NTSTATUS status = load_acl(fs, NULL, path, &parent);
    if (!NT_SUCCESS(status) || !parent)
        return status;
    GENERIC_MAPPING mapping = {FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_GENERIC_EXECUTE, FILE_ALL_ACCESS};
    if (!CreatePrivateObjectSecurityEx(parent, NULL, &created, NULL, directory,
        SEF_DACL_AUTO_INHERIT, FSP_FSCTL_TRANSACT_REQ_TOKEN_HANDLE(req->Req.Create.AccessToken), &mapping)) {
        LocalFree(parent);
        return STATUS_ACCESS_DENIED;
    }
    LocalFree(parent);
    PACL acl;
    BOOL present, ignored;
    if (!GetSecurityDescriptorDacl(created, &present, &acl, &ignored) || !present || !acl)
        status = STATUS_ACCESS_DENIED;
    else for (DWORD i = 0; i < acl->AceCount; i++) {
        ACE_HEADER *header;
        if (!GetAce(acl, i, (PVOID *)&header)) {
            status = STATUS_ACCESS_DENIED;
            break;
        }
        if (header->AceFlags & INHERITED_ACE) {
            status = encode_acl(created, text, length, &mode);
            break;
        }
    }
    DestroyPrivateObjectSecurity(&created);
    return status;
}
