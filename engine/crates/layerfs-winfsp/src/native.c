// Native WinFsp 2.2 SDK boundary for the x64 spike. No SDK structs cross into Rust.
#include <winfsp/winfsp.h>
#include <sddl.h>
#include <stdlib.h>
#include <stddef.h>
#include <wchar.h>

typedef struct {
    UINT64 serial, handle, size, time;
    UINT32 directory, mode, reparse, aliases, attributes;
} Node;

typedef struct {
    Node node;
    PWSTR path, other;
    PVOID buffer;
    UINT64 offset;
    ULONG length, transferred;
    UINT32 flags;
    PWSTR normalized;
    UINT32 capacity, used;
} Call;

// Match the private x64 ABI assertions in native.rs, including padding.
C_ASSERT(sizeof(WCHAR) == 2 && sizeof(NTSTATUS) == 4 && sizeof(BOOLEAN) == 1);
C_ASSERT(sizeof(Node) == 56 && __alignof(Node) == 8);
C_ASSERT(offsetof(Node, serial) == 0);
C_ASSERT(offsetof(Node, handle) == 8);
C_ASSERT(offsetof(Node, size) == 16);
C_ASSERT(offsetof(Node, time) == 24);
C_ASSERT(offsetof(Node, directory) == 32);
C_ASSERT(offsetof(Node, mode) == 36);
C_ASSERT(offsetof(Node, reparse) == 40);
C_ASSERT(offsetof(Node, aliases) == 44);
C_ASSERT(offsetof(Node, attributes) == 48);
C_ASSERT(sizeof(Call) == 120 && __alignof(Call) == 8);
C_ASSERT(offsetof(Call, node) == 0);
C_ASSERT(offsetof(Call, path) == 56);
C_ASSERT(offsetof(Call, other) == 64);
C_ASSERT(offsetof(Call, buffer) == 72);
C_ASSERT(offsetof(Call, offset) == 80);
C_ASSERT(offsetof(Call, length) == 88);
C_ASSERT(offsetof(Call, transferred) == 92);
C_ASSERT(offsetof(Call, flags) == 96);
C_ASSERT(offsetof(Call, normalized) == 104);
C_ASSERT(offsetof(Call, capacity) == 112);
C_ASSERT(offsetof(Call, used) == 116);

// Cleanup (last handle) and Close (last kernel reference) are different.
typedef struct Context {
    Node node;
    struct Context *next, *prev;
    UINT32 opener;
    BOOLEAN cleaned, writable, created;
    PWSTR writable_path;
} Context;

typedef struct {
    Context *head;
    PCWSTR backing;
    BOOLEAN fold;
    PVOID mount;
    PSECURITY_DESCRIPTOR security, read, traverse;
    FSP_FILE_SYSTEM_OPERATION_GUARD *leave;
} Volume;

extern NTSTATUS lfs_call(PVOID mount, UINT32 op, Call *call);

static NTSTATUS invoke(FSP_FILE_SYSTEM *fs, UINT32 op, Call *call)
{
    Volume *volume = fs->UserContext;
    return lfs_call(volume->mount, op, call);
}

// WinFsp has consumed our callback result and composed the response.
// Settle its VFS tickets before returning the SDK's coarse operation lock.
static NTSTATUS leave(FSP_FILE_SYSTEM *fs, FSP_FSCTL_TRANSACT_REQ *request,
    FSP_FSCTL_TRANSACT_RSP *response)
{
    Volume *v = fs->UserContext;
    Call c = {0};
    invoke(fs, 11, &c);
    return v->leave(fs, request, response);
}

static UINT32 attributes_for(Node *node)
{
    if (node->reparse)
        return FILE_ATTRIBUTE_REPARSE_POINT | (node->directory ? FILE_ATTRIBUTE_DIRECTORY : 0);
    if (node->directory)
        return FILE_ATTRIBUTE_DIRECTORY | node->attributes;
    UINT32 attrs = node->attributes | (node->mode & 0222 ? 0 : FILE_ATTRIBUTE_READONLY);
    return attrs ? attrs : FILE_ATTRIBUTE_NORMAL;
}

static void info(Node *node, FSP_FSCTL_FILE_INFO *out)
{
    memset(out, 0, sizeof(*out));
    out->FileAttributes = attributes_for(node);
    out->ReparseTag = node->reparse ? IO_REPARSE_TAG_SYMLINK : 0;
    out->FileSize = node->size;
    out->AllocationSize = (node->size + 4095) & ~4095ULL;
    out->CreationTime = out->LastAccessTime = out->LastWriteTime = out->ChangeTime = node->time;
    out->IndexNumber = node->serial;
}

static NTSTATUS volume_info(FSP_FILE_SYSTEM *fs, FSP_FSCTL_VOLUME_INFO *out)
{
    Volume *v = fs->UserContext;
    ULARGE_INTEGER free_bytes, total;
    if (!GetDiskFreeSpaceExW(v->backing, &free_bytes, &total, NULL))
        return STATUS_IO_DEVICE_ERROR;
    out->TotalSize = total.QuadPart;
    out->FreeSize = free_bytes.QuadPart;
    memcpy(out->VolumeLabel, L"LayerFS", 14);
    out->VolumeLabelLength = 14;
    return STATUS_SUCCESS;
}

#include "security.h"

static NTSTATUS reparse_data(FSP_FILE_SYSTEM *fs, PVOID file, PWSTR name, PVOID buffer, PSIZE_T size)
{
    WCHAR target[4096];
    Call c = {0};
    if (file)
        c.node = *(Node *)file;
    else
        c.path = name;
    c.buffer = buffer ? target : NULL;
    c.length = _countof(target);
    NTSTATUS status = invoke(fs, 15, &c);
    if (!NT_SUCCESS(status) || !buffer)
        return status;
    ULONG bytes = c.transferred * sizeof(WCHAR);
    ULONG total = FIELD_OFFSET(REPARSE_DATA_BUFFER, SymbolicLinkReparseBuffer.PathBuffer) + bytes;
    if (!size || *size < total)
        return STATUS_BUFFER_TOO_SMALL;
    PREPARSE_DATA_BUFFER data = buffer;
    memset(data, 0, total);
    data->ReparseTag = IO_REPARSE_TAG_SYMLINK;
    data->ReparseDataLength = (USHORT)(total - REPARSE_DATA_BUFFER_HEADER_SIZE);
    data->SymbolicLinkReparseBuffer.Flags = SYMLINK_FLAG_RELATIVE;
    data->SymbolicLinkReparseBuffer.SubstituteNameLength = (USHORT)bytes;
    data->SymbolicLinkReparseBuffer.PrintNameLength = (USHORT)bytes;
    memcpy(data->SymbolicLinkReparseBuffer.PathBuffer, target, bytes);
    *size = total;
    return STATUS_SUCCESS;
}

static NTSTATUS reparse_by_name(FSP_FILE_SYSTEM *fs, PVOID ctx, PWSTR path,
    BOOLEAN directory, PVOID buffer, PSIZE_T size)
{
    return reparse_data(fs, NULL, path, buffer, size);
}

static NTSTATUS resolve(FSP_FILE_SYSTEM *fs, PWSTR path, UINT32 index, BOOLEAN last,
    PIO_STATUS_BLOCK io, PVOID buffer, PSIZE_T size)
{
    return FspFileSystemResolveReparsePoints(fs, reparse_by_name, NULL,
        path, index, last, io, buffer, size);
}

static NTSTATUS by_name(FSP_FILE_SYSTEM *fs, PWSTR name, PUINT32 attributes,
    PSECURITY_DESCRIPTOR out, SIZE_T *size)
{
    Call c = {0};
    c.path = name;
    NTSTATUS status = invoke(fs, 1, &c);
    if (!NT_SUCCESS(status)) {
        if (status == STATUS_NOT_A_DIRECTORY &&
            FspFileSystemFindReparsePoint(fs, reparse_by_name, NULL, name, attributes))
            return STATUS_REPARSE;
        return status;
    }
    if (attributes)
        *attributes = attributes_for(&c.node);
    return descriptor_for(fs, &c.node, out, size);
}

static NTSTATUS acquire(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 access,
    PVOID *context, FSP_FSCTL_FILE_INFO *out, UINT32 op, UINT32 attributes, PWSTR target, PSECURITY_DESCRIPTOR descriptor)
{
    Context *ctx = calloc(1, sizeof(Context));
    if (!ctx)
        return STATUS_INSUFFICIENT_RESOURCES;
    Call c = {0};
    c.path = name;
    c.other = target;
    c.node.attributes = attributes;
    c.flags = (options & FILE_DIRECTORY_FILE ? 1 : 0) |
        (access & (FILE_WRITE_DATA | FILE_APPEND_DATA) ? 2 : 0);
    if ((c.flags & 2) && !(c.flags & 1)) {
        ctx->writable_path = _wcsdup(name);
        if (!ctx->writable_path) {
            free(ctx);
            return STATUS_INSUFFICIENT_RESOURCES;
        }
    }
    FSP_FSCTL_OPEN_FILE_INFO *open_info = FspFileSystemGetOpenFileInfo(out);
    if (((Volume *)fs->UserContext)->fold) {
        c.normalized = open_info->NormalizedName;
        c.capacity = open_info->NormalizedNameSize;
    }
    PWSTR text = NULL;
    NTSTATUS status = STATUS_SUCCESS;
    if (op == 3)
        status = child_acl(fs, name, !!(c.flags & 1), descriptor, &text, &c.length);
    if (NT_SUCCESS(status)) {
        c.buffer = text;
        status = invoke(fs, op, &c);
    }
    LocalFree(text);
    if (!NT_SUCCESS(status)) {
        free(ctx->writable_path);
        free(ctx);
        return status;
    }
    Volume *v = fs->UserContext;
    // Aliases are separate WinFsp file nodes. They must not get
    // independent writable page caches for the same LayerFS inode.
    if (c.node.aliases && !c.node.directory)
        FspFileSystemGetOperationContext()->Response->Rsp.Create.Opened.DisableCache = 1;
    if (c.normalized) open_info->NormalizedNameSize = (UINT16)c.used;
    ctx->node = c.node;
    ctx->opener = FspFileSystemOperationProcessId();
    ctx->created = op == 3;
    ctx->writable = !!(c.flags & 2) && !c.node.directory;
    ctx->next = v->head;
    if (v->head)
        v->head->prev = ctx;
    v->head = ctx;
    *context = ctx;
    info(&ctx->node, out);
    return STATUS_SUCCESS;
}

static NTSTATUS open_node(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 access,
    PVOID *context, FSP_FSCTL_FILE_INFO *out)
{
    return acquire(fs, name, options, access, context, out, 2, 0, NULL, NULL);
}

static NTSTATUS parse_target(PVOID extra, SIZE_T length, WCHAR target[4097])
{
    PREPARSE_DATA_BUFFER data = extra;
    ULONG start = FIELD_OFFSET(REPARSE_DATA_BUFFER, SymbolicLinkReparseBuffer.PathBuffer);
    if (!data || length < start || data->ReparseTag != IO_REPARSE_TAG_SYMLINK ||
        data->SymbolicLinkReparseBuffer.Flags != SYMLINK_FLAG_RELATIVE ||
        data->ReparseDataLength + REPARSE_DATA_BUFFER_HEADER_SIZE != length)
        return STATUS_NOT_SUPPORTED;
    ULONG offset = data->SymbolicLinkReparseBuffer.SubstituteNameOffset;
    ULONG bytes = data->SymbolicLinkReparseBuffer.SubstituteNameLength;
    if ((offset | bytes) & 1 || !bytes || bytes > 4096 * sizeof(WCHAR) || start + offset + bytes > length)
        return STATUS_IO_REPARSE_DATA_INVALID;
    memcpy(target, (BYTE *)extra + start + offset, bytes);
    target[bytes / 2] = 0;
    if (wcslen(target) != bytes / 2)
        return STATUS_IO_REPARSE_DATA_INVALID;
    return STATUS_SUCCESS;
}

static NTSTATUS set_reparse(FSP_FILE_SYSTEM *fs, PVOID file, PWSTR name, PVOID extra, SIZE_T length)
{
    Context *ctx = file;
    Volume *v = fs->UserContext;
    if (!ctx->created || ctx->cleaned || ctx->node.reparse || !name)
        return STATUS_NOT_SUPPORTED;
    for (Context *other = v->head; other; other = other->next)
        if (other != ctx && other->node.serial == ctx->node.serial)
            return STATUS_SHARING_VIOLATION;
    WCHAR target[4097];
    NTSTATUS status = parse_target(extra, length, target);
    if (!NT_SUCCESS(status))
        return status;
    Call c = {0};
    c.node = ctx->node;
    c.path = name;
    c.other = target;
    status = invoke(fs, 17, &c);
    if (NT_SUCCESS(status))
        ctx->node = c.node;
    return status;
}

static NTSTATUS create_ex(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 access,
    UINT32 attributes, PSECURITY_DESCRIPTOR descriptor, UINT64 allocation,
    PVOID extra, ULONG length, BOOLEAN reparse, PVOID *context, FSP_FSCTL_FILE_INFO *out)
{
    if (!reparse)
        return acquire(fs, name, options, access, context, out, 3, attributes, NULL, descriptor);
    if (FspFileSystemGetOperationContext()->Request->Req.Create.SecurityDescriptor.Size)
        return STATUS_NOT_SUPPORTED;
    WCHAR target[4097];
    NTSTATUS status = parse_target(extra, length, target);
    if (!NT_SUCCESS(status))
        return status;
    return acquire(fs, name, options, access, context, out, 16, attributes, target, NULL);
}

static void close_node(FSP_FILE_SYSTEM *fs, PVOID file)
{
    Call c = {0};
    c.node = *(Node *)file;
    invoke(fs, 4, &c);
    Context *ctx = file;
    Volume *v = fs->UserContext;
    if (ctx->next)
        ctx->next->prev = ctx->prev;
    if (ctx->prev)
        ctx->prev->next = ctx->next;
    else
        v->head = ctx->next;
    free(ctx->writable_path);
    free(ctx);
}

static NTSTATUS get_info(FSP_FILE_SYSTEM *fs, PVOID file, FSP_FSCTL_FILE_INFO *out)
{
    Call c = {0};
    c.node = *(Node *)file;
    NTSTATUS status = invoke(fs, 5, &c);
    if (NT_SUCCESS(status))
        info(&c.node, out);
    return status;
}

static NTSTATUS flush(FSP_FILE_SYSTEM *fs, PVOID file, FSP_FSCTL_FILE_INFO *out)
{
    // Writes publish synchronously into the overlay. Flush never commits.
    return file ? get_info(fs, file, out) : STATUS_SUCCESS;
}

static NTSTATUS read_data(FSP_FILE_SYSTEM *fs, PVOID file, PVOID buffer, UINT64 offset,
    ULONG length, PULONG transferred)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.buffer = buffer;
    c.offset = offset;
    c.length = length;
    NTSTATUS status = invoke(fs, 6, &c);
    *transferred = c.transferred;
    return status;
}

static NTSTATUS write_data(FSP_FILE_SYSTEM *fs, PVOID file, PVOID buffer, UINT64 offset,
    ULONG length, BOOLEAN append, BOOLEAN constrained, PULONG transferred, FSP_FSCTL_FILE_INFO *out)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.buffer = buffer;
    c.offset = offset;
    c.length = length;
    c.flags = (append ? 1 : 0) | (constrained ? 2 : 0);
    NTSTATUS status = invoke(fs, 7, &c);
    *transferred = c.transferred;
    if (NT_SUCCESS(status))
        info(&c.node, out);
    return status;
}

static NTSTATUS resize(FSP_FILE_SYSTEM *fs, PVOID file, UINT64 size, BOOLEAN allocation,
    FSP_FSCTL_FILE_INFO *out)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.offset = size;
    c.flags = allocation;
    NTSTATUS status = invoke(fs, 8, &c);
    if (NT_SUCCESS(status))
        info(&c.node, out);
    return status;
}

static NTSTATUS overwrite(FSP_FILE_SYSTEM *fs, PVOID file, UINT32 attrs,
    BOOLEAN replace, UINT64 allocation, FSP_FSCTL_FILE_INFO *out)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.flags = attrs;
    c.offset = replace;
    NTSTATUS status = invoke(fs, 22, &c);
    if (NT_SUCCESS(status))
        info(&c.node, out);
    return status;
}

static NTSTATUS can_delete(FSP_FILE_SYSTEM *fs, PVOID file, PWSTR path)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.path = path;
    return invoke(fs, 12, &c);
}

static void cleanup(FSP_FILE_SYSTEM *fs, PVOID file, PWSTR path, ULONG flags)
{
    ((Context *)file)->cleaned = TRUE;
    if (flags & FspCleanupDelete) {
        Call c = {0};
        c.node = *(Node *)file;
        c.path = path;
        invoke(fs, 13, &c);
    } else if (flags & FspCleanupSetArchiveBit) {
        Call c = {0};
        c.node = *(Node *)file;
        if (!c.node.reparse && !c.node.directory)
            invoke(fs, 21, &c);
    }
}

static NTSTATUS basic(FSP_FILE_SYSTEM *fs, PVOID file, UINT32 attributes,
    UINT64 created, UINT64 accessed, UINT64 modified, UINT64 changed, FSP_FSCTL_FILE_INFO *out)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.flags = attributes;
    c.offset = modified;
    NTSTATUS status = invoke(fs, 14, &c);
    if (NT_SUCCESS(status))
        info(&c.node, out);
    return status;
}

// A writable mapping can outlive its last user handle. The one drain
// open after disposal must use the new path, including a renamed ancestor.
// Allocate before publishing the rename and keep old names on refusal.
typedef struct RenamePath {
    struct RenamePath *next;
    Context *context;
    PWSTR path;
} RenamePath;

static NTSTATUS move_node(FSP_FILE_SYSTEM *fs, PVOID file, PWSTR src, PWSTR dst, BOOLEAN replace)
{
    Volume *v = fs->UserContext;
    Node node = *(Node *)file;
    size_t from = wcslen(src), to = wcslen(dst);
    NTSTATUS status = STATUS_INSUFFICIENT_RESOURCES;
    RenamePath *paths = NULL;
    for (Context *ctx = v->head; ctx; ctx = ctx->next) {
        PCWSTR path = ctx->writable_path;
        if (!ctx->writable || !path)
            continue;
        size_t units = wcslen(path);
        if (node.directory) {
            if (units <= from || path[from] != L'\\')
                continue;
        } else if (units != from || ctx->node.serial != node.serial)
            continue;
        // A hard link to the same inode may have a different name.
        int order = CompareStringOrdinal(src, (int)from, path, (int)from, v->fold);
        if (!order) {
            status = STATUS_INVALID_PARAMETER;
            goto finish;
        }
        if (order != CSTR_EQUAL)
            continue;
        RenamePath *job = malloc(sizeof(*job));
        if (!job)
            goto finish;
        job->path = malloc((to + units - from + 1) * sizeof(WCHAR));
        if (!job->path) {
            free(job);
            goto finish;
        }
        memcpy(job->path, dst, to * sizeof(WCHAR));
        memcpy(job->path + to, path + from, (units - from + 1) * sizeof(WCHAR));
        job->context = ctx;
        job->next = paths;
        paths = job;
    }
    Call c = {0};
    c.node = node;
    c.path = src;
    c.other = dst;
    c.flags = replace;
    status = invoke(fs, 9, &c);
finish:
    while (paths) {
        RenamePath *job = paths;
        paths = job->next;
        if (NT_SUCCESS(status)) {
            free(job->context->writable_path);
            job->context->writable_path = job->path;
        } else
            free(job->path);
        free(job);
    }
    return status;
}

static NTSTATUS list(FSP_FILE_SYSTEM *fs, PVOID file, PWSTR pattern, PWSTR marker,
    PVOID buffer, ULONG length, PULONG transferred)
{
    Call c = {0};
    c.node = *(Node *)file;
    c.path = marker;
    c.buffer = buffer;
    c.length = length;
    NTSTATUS status = invoke(fs, 10, &c);
    *transferred = c.transferred;
    return status;
}

int lfs_compare(PCWSTR a, int alen, PCWSTR b, int blen)
{
    return CompareStringOrdinal(a, alen, b, blen, TRUE);
}

BOOLEAN lfs_append(Call *c, Node *node, const WCHAR *name, UINT32 length)
{
    union {
        FSP_FSCTL_DIR_INFO entry;
        BYTE space[sizeof(FSP_FSCTL_DIR_INFO) + 255 * sizeof(WCHAR)];
    } row = {0};
    if (node) {
        if (length > 255)
            return FALSE;
        row.entry.Size = (UINT16)(sizeof(FSP_FSCTL_DIR_INFO) + length * sizeof(WCHAR));
        info(node, &row.entry.FileInfo);
        memcpy(row.entry.FileNameBuf, name, length * sizeof(WCHAR));
    }
    return FspFileSystemAddDirInfo(node ? &row.entry : NULL, c->buffer, c->length, &c->transferred);
}

static FSP_FILE_SYSTEM_INTERFACE interface_table = {
    .GetVolumeInfo = volume_info,
    .GetSecurityByName = by_name,
    .CreateEx = create_ex,
    .ResolveReparsePoints = resolve,
    .GetReparsePoint = reparse_data,
    .SetReparsePoint = set_reparse,
    .Open = open_node,
    .Overwrite = overwrite,
    .Close = close_node,
    .Read = read_data,
    .Write = write_data,
    .Flush = flush,
    .GetFileInfo = get_info,
    .SetFileSize = resize,
    .CanDelete = can_delete,
    .Cleanup = cleanup,
    .SetBasicInfo = basic,
    .Rename = move_node,
    .GetSecurity = security,
    .SetSecurity = set_security,
    .ReadDirectory = list,
};

static BOOL private_acl(PSECURITY_DESCRIPTOR *security, PCWSTR access)
{
    BYTE user[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
    HANDLE token;
    DWORD size;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token))
        return FALSE;
    BOOL ok = GetTokenInformation(token, TokenUser, user, sizeof(user), &size);
    CloseHandle(token);
    PWSTR sid;
    if (!ok || !ConvertSidToStringSidW(((TOKEN_USER *)user)->User.Sid, &sid))
        return FALSE;
    WCHAR sddl[768];
    int written = swprintf_s(sddl, 768, L"O:%lsG:%lsD:P(A;;%ls;;;%ls)", sid, sid, access, sid);
    LocalFree(sid);
    return written > 0 && ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl, SDDL_REVISION_1, security, NULL);
}

// Resolve only the machine installation, never the caller's working directory.
NTSTATUS lfs_probe(UINT32 *version)
{
    WCHAR path[MAX_PATH];
    // Leave room for the suffix before the checked append.
    DWORD size = sizeof(path) - sizeof(L"bin\\winfsp-x64.dll") + sizeof(WCHAR);
    if (ERROR_SUCCESS != RegGetValueW(HKEY_LOCAL_MACHINE, L"" FSP_FSCTL_PRODUCT_FULL_REGKEY,
        L"InstallDir", RRF_RT_REG_SZ, NULL, path, &size) ||
        wcscat_s(path, MAX_PATH, L"bin\\winfsp-x64.dll") != 0 ||
        !LoadLibraryExW(path, NULL, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32))
        return STATUS_DLL_NOT_FOUND;
    return FspVersion(version);
}

// If a writable section outlives Cleanup, the earlier purge cannot
// evict it. Give each such file one fresh cleanup after view disposal.
// This is only a drain request: the final Close is the actual proof.
// Snapshot names under the guard and never re-enter the volume holding it.
typedef struct Drain {
    struct Drain *next;
    WCHAR path[1];
} Drain;

BOOLEAN lfs_pause(FSP_FILE_SYSTEM *fs)
{
    if (!TryAcquireSRWLockExclusive(&fs->OpGuardLock))
        return FALSE;
    Volume *v = fs->UserContext;
    Drain *pending = NULL;
    for (Context *ctx = v->head; ctx; ctx = ctx->next) {
        if (!ctx->cleaned || !ctx->writable || !ctx->writable_path)
            continue;
        size_t units = _countof(L"\\\\?\\GLOBALROOT") + wcslen(fs->VolumeName) +
            wcslen(ctx->writable_path);
        Drain *job = malloc(sizeof(Drain) + units * sizeof(WCHAR));
        if (!job)
            break; // pending writers still refuse the operation
        int length = swprintf_s(job->path, units, L"\\\\?\\GLOBALROOT%ls%ls",
            fs->VolumeName, ctx->writable_path);
        if (length <= 0) {
            free(job);
            break;
        }
        job->next = pending;
        pending = job;
    }
    if (!pending)
        return TRUE;
    ReleaseSRWLockExclusive(&fs->OpGuardLock);
    while (pending) {
        Drain *job = pending;
        pending = job->next;
        HANDLE h = CreateFileW(job->path, GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
            OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, NULL);
        if (h != INVALID_HANDLE_VALUE)
            CloseHandle(h);
        free(job);
    }
    // Join any Close already executing for the drain itself.
    AcquireSRWLockExclusive(&fs->OpGuardLock);
    return TRUE;
}

// Caller holds the operation guard. A mapped writable file may still
// publish writes after Cleanup. Keep it busy until the final Close.
void lfs_busy(FSP_FILE_SYSTEM *fs, UINT64 *handles, UINT64 *writers,
    UINT32 *opener, UINT64 *inode)
{
    Volume *v = fs->UserContext;
    for (Context *ctx = v->head; ctx; ctx = ctx->next) {
        // A diagnostic sample only. A duplicated handle or retained mapped
        // view can outlive the original process.
        if ((!ctx->cleaned || ctx->writable) && !*inode) {
            *opener = ctx->opener;
            *inode = ctx->node.serial;
        }
        *handles += !ctx->cleaned;
        *writers += ctx->writable;
    }
}

void lfs_resume(FSP_FILE_SYSTEM *fs)
{
    ReleaseSRWLockExclusive(&fs->OpGuardLock);
}

NTSTATUS lfs_start(PVOID mount, PWSTR point, PCWSTR backing, BOOLEAN fold, BOOLEAN network, FSP_FILE_SYSTEM **result)
{
    Volume *v = calloc(1, sizeof(Volume));
    if (!v)
        return STATUS_INSUFFICIENT_RESOURCES;
    v->mount = mount;
    v->fold = fold;
    v->backing = backing;
    if (!private_acl(&v->security, L"FA") || !private_acl(&v->read, L"FR") ||
        !private_acl(&v->traverse, L"FRFX")) {
        LocalFree(v->security);
        LocalFree(v->read);
        LocalFree(v->traverse);
        free(v);
        return STATUS_ACCESS_DENIED;
    }
    FSP_FSCTL_VOLUME_PARAMS p = {0};
    p.Version = sizeof(p);
    p.SectorSize = 512;
    p.SectorsPerAllocationUnit = 8;
    p.MaxComponentLength = 255;
    p.CaseSensitiveSearch = !fold;
    p.CasePreservedNames = 1;
    p.UnicodeOnDisk = 1;
    p.PersistentAcls = 1;
    p.ReparsePoints = 1;
    // An open descriptor keeps its VFS inode after the binding is removed.
    // Permit explicit FileDispositionInfoEx / FileRenameInfoEx requests.
    p.SupportsPosixUnlinkRename = 1;
    p.UmFileContextIsUserContext2 = 1;
    p.FlushAndPurgeOnCleanup = 1;
    // Re-query metadata, DACLs and directory contents after each operation.
    p.FileInfoTimeout = 0;
    p.DirInfoTimeoutValid = 1;
    p.DirInfoTimeout = 0;
    p.SecurityTimeoutValid = 1;
    p.SecurityTimeout = 0;
    wcscpy_s(p.FileSystemName, _countof(p.FileSystemName), L"LayerFS");
    FSP_FILE_SYSTEM *fs = NULL;
    // A WinFsp network redirector volume is still served by this process.
    // No SMB listener. Distinct live owners must not share a UNC prefix.
    if (network)
        swprintf_s(p.Prefix, _countof(p.Prefix), L"\\layerfs.invalid\\workspace-%lu",
            GetCurrentProcessId());
    PWSTR device = network ? L"" FSP_FSCTL_NET_DEVICE_NAME : L"" FSP_FSCTL_DISK_DEVICE_NAME;
    NTSTATUS status = FspFileSystemCreate(device, &p, &interface_table, &fs);
    if (NT_SUCCESS(status)) {
        fs->UserContext = v;
        FspFileSystemSetOperationGuardStrategy(fs, FSP_FILE_SYSTEM_OPERATION_GUARD_STRATEGY_COARSE);
        v->leave = fs->LeaveOperation;
        FspFileSystemSetOperationGuard(fs, fs->EnterOperation, leave);
        status = FspFileSystemSetMountPoint(fs, point);
        if (NT_SUCCESS(status)) {
            status = FspFileSystemStartDispatcher(fs, 2);
            if (NT_SUCCESS(status)) {
                *result = fs;
                return status;
            }
            FspFileSystemRemoveMountPoint(fs);
        }
        FspFileSystemDelete(fs);
    }
    LocalFree(v->security);
    LocalFree(v->read);
    LocalFree(v->traverse);
    free(v);
    return status;
}

void lfs_stop(FSP_FILE_SYSTEM *fs)
{
    Volume *v = fs->UserContext;
    FspFileSystemRemoveMountPoint(fs);
    FspFileSystemStopDispatcher(fs);
    // No callback can access a descriptor after the dispatcher has joined.
    while (v->head)
        close_node(fs, v->head);
    FspFileSystemDelete(fs);
    LocalFree(v->security);
    LocalFree(v->read);
    LocalFree(v->traverse);
    free(v);
}
