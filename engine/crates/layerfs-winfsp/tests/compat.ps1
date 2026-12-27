# Invoked by verify-cli.ps1 inside its bounded child with its own Store.
# Windows symlink creation needs Developer Mode or SeCreateSymbolicLinkPrivilege.
$src = [IO.Directory]::CreateDirectory("$root\links").FullName
[IO.File]::WriteAllText("$src\original", 'hello')
$null = New-Item -ItemType HardLink -Path "$src\imported" -Target "$src\original"
$null = [IO.File]::CreateSymbolicLink("$src\relative", "original")
$null = Invoke-LayerCommand project init local/links $src
function Set-PrivateRights([string]$Path, [string]$Rights) {
    $acl = Get-Acl -LiteralPath $Path
    $who = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl.SetAccessRuleProtection($true,$false)
    $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($who,$Rights,'Allow'))
    [IO.FileSystemAclExtensions]::SetAccessControl((Get-Item -LiteralPath $Path -Force),$acl)
}
$active = $null
try {
    $owner = Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name links
    $active = 'host:links'
    if ($owner -notmatch '^host:links [A-Z]: local/links work pid=(\d+)$') { throw 'Unexpected host' }
    $process = [Diagnostics.Process]::GetProcessById([int]$Matches[1])
    Assert-Native ($process.MainModule.FileName -eq $daemon) 'wrong process'
    Confirm-Refusal 'lease unavailable' @('workspace','recover',$active)
    $null = Invoke-LayerCommand workspace hardlink $active original second
    $null = Invoke-LayerCommand workspace symlink $active original third
    Confirm-Refusal 'link refused' @('workspace','symlink',$active,'../outside','escape')
    Confirm-Refusal 'link refused' @('workspace','hardlink',$active,'original','second')
    $null = [IO.File]::CreateSymbolicLink("$Drive\native", 'original')
    $null = [IO.Directory]::CreateDirectory("$Drive\tree")
    [IO.File]::WriteAllText("$Drive\tree\leaf", 'leaf')
    $null = [IO.Directory]::CreateSymbolicLink("$Drive\dir", 'tree')
    Assert-Native ([IO.File]::ReadAllText("$Drive\dir\leaf") -ceq 'leaf') 'directory link'
    $ids = foreach ($name in 'original','second','imported') {
        $id = (fsutil.exe file queryfileid "$Drive\$name") -replace '^.*0x',''
        Assert-Native ($LASTEXITCODE -eq 0 -and $id -match '^[a-f0-9]+$') 'missing file ID'
        $id
    }
    Assert-Native (($ids | Sort-Object -Unique).Count -eq 1) 'aliases differ'
    # Avoid testing the private read-ahead buffer of FileStream.
    $reader = [IO.FileStream]::new("$Drive\second",'Open','Read','ReadWrite',1)
    try {
        Assert-Native ($reader.ReadByte() -eq 104) 'initial read'
        [IO.File]::WriteAllText("$Drive\imported",'New longer')
        $reader.Position = 0
        Assert-Native ($reader.ReadByte() -eq 78 -and $reader.Length -eq 10) 'stale alias cache'
    } finally { $reader.Dispose() }

    $null = [IO.Directory]::CreateDirectory("$Drive\protected")
    Set-PrivateRights "$Drive\protected" ReadAndExecute
    $denied = $false
    try { [IO.File]::WriteAllText("$Drive\protected\denied",'x') }
    catch [UnauthorizedAccessException] { $denied = $true }
    Assert-Native $denied 'directory ACL failed to block creation'
    Confirm-Refusal 'link refused' @('workspace','hardlink',$active,'original','protected/new')
    $path = "$Drive\access"
    [IO.File]::WriteAllText($path,'private')
    [IO.File]::SetAttributes($path,'ReadOnly')
    [IO.File]::SetAttributes($path,'Normal')
    Set-PrivateRights $path Read
    $expected = (Get-Acl -LiteralPath $path).Sddl
    $denied = $false
    try { [IO.File]::WriteAllText($path,'denied') } catch [UnauthorizedAccessException] { $denied = $true }
    Assert-Native $denied 'read-only ACL did not block write'
    $acl = Get-Acl -LiteralPath $path
    $everyone = [Security.Principal.SecurityIdentifier]::new('S-1-1-0')
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($everyone,'Read','Allow'))
    $denied = $false
    try { [IO.FileSystemAclExtensions]::SetAccessControl([IO.FileInfo]::new($path),$acl) } catch { $denied = $true }
    Assert-Native ($denied -and (Get-Acl $path).Sddl -ceq $expected) 'non-owner grant'
    [IO.File]::WriteAllText("$Drive\mapped",'abc')
    $map = [IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile("$Drive\mapped",[IO.FileMode]::Open)
    $view = $map.CreateViewAccessor()
    $map.Dispose()
    try {
        $view.Write(1,[byte]88)
        $view.Flush()
        Confirm-Refusal 'busy' @('workspace','commit',$active)
        Confirm-Refusal 'busy' @('workspace','unmount',$active)
    } finally { $view.Dispose() }
    # UnmapViewOfFile may return before WinFsp dispatches the final Close.
    # Wait for that event before the single Commit attempt, keeping both
    # busy refusals above and all publication checks below.
    $closing=[Diagnostics.Stopwatch]::StartNew()
    while ((Invoke-LayerCommand workspace status $active) -notmatch '\bopens=0\b') {
        if ($closing.ElapsedMilliseconds -ge 4000) {throw 'Mapped writer still open after disposal'}
        Start-Sleep -Milliseconds 30
    }
    $saved = Invoke-LayerCommand workspace commit $active -m 'links, ACLs and mapped write'
    Assert-Native ($saved -match '^committed ') 'missing commit'
    Confirm-Clean $active

    # Terminate only the owner launched above. Keep the orphan for inspection.
    [IO.File]::WriteAllText("$Drive\original",'not committed')
    $process.Kill()
    if (!$process.WaitForExit(8000)) { throw 'owner did not exit' }
    $active = $null
    $recovered = Invoke-LayerCommand workspace recover host:links
    $active = 'host:links'
    Assert-Native ($recovered.Contains('uncommitted data not restored')) 'recovery result'
    Confirm-Clean $active
    foreach ($name in 'original','second','third','relative','imported','native') {
        Assert-Native ([IO.File]::ReadAllText("$Drive\$name") -ceq 'New longer') "recovery of $name"
    }
    Assert-Native ([IO.File]::ReadAllText("$Drive\mapped") -ceq 'aXc') 'mapped data'
    Assert-Native ([IO.File]::ReadAllText("$Drive\dir\leaf") -ceq 'leaf') 'directory link after recovery'
    Assert-Native ((Get-Acl $path).Sddl -ceq $expected) 'ACL changed after recovery'
    Set-PrivateRights $path FullControl
    [IO.File]::WriteAllText($path,'restored')
    [IO.File]::Delete("$Drive\native")
    [IO.Directory]::Delete("$Drive\dir")
    [IO.File]::Delete("$Drive\second")
    Assert-Native ([IO.File]::ReadAllText("$Drive\original") -ceq 'New longer') 'unlink destroyed original'
    Assert-Native ([IO.File]::ReadAllText("$Drive\tree\leaf") -ceq 'leaf') 'unlink destroyed directory'
    $null = Invoke-LayerCommand workspace unmount $active --discard
    $active = $null
    Assert-Native (!(Get-ChildItem "$root\LayerFS-native" -Filter '*.endpoint')) 'live registration leak'
    Write-Host 'PASS links, owner DACL, cache checks and process crash recovery'
} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
