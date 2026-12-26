# One logon-local mapping. Do not import an existing Windows SMB session.
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
$ErrorActionPreference='Stop'
$phase='validate invitation'
$ProgressPreference='SilentlyContinue'
function Mount-Drive($Drive,$Tag,$Role,$Port,$Password) {
    if ($Role -notin 'owner','reader','writer' -or $Tag -cnotmatch '^[0-9a-f]{32}$' -or $Password -cnotmatch '^[A-F0-9]{48}$') {
        throw 'Invalid SMB grant'
    }
    if ([IO.DriveInfo]::GetDrives().Name -contains "$Drive\") { throw 'Drive already in use' }
    $script:phase='check current mappings'
    $admin=[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if (($admin -and @(Get-SmbConnection | Where-Object ServerName -eq '127.0.0.1').Count) -or
        @(Get-SmbMapping | Where-Object RemotePath -like '\\127.0.0.1\*').Count) {
        throw 'Refusing to share an existing loopback SMB connection'
    }
    $share="lfs-$Tag-$Role"
    $credential=[PSCredential]::new("LFSSMB\lfs$Role",(ConvertTo-SecureString $Password -AsPlainText -Force))
    $script:phase='encrypted SMB mount'
    $mapping=New-SmbMapping -LocalPath $Drive -RemotePath "\\127.0.0.1\$share" -TcpPort $Port -Persistent $false -Credential $credential -RequireIntegrity $true -RequirePrivacy $true
    try {
        # Standard users can inspect their own mappings. System-wide
        # Get-SmbConnection inventory is restricted on Windows.
        $script:phase='check encrypted mapping'
        if ($mapping.Status -ne 'OK' -or $mapping.RemotePath -ne "\\127.0.0.1\$share") {throw 'Unexpected SMB mapping'}
        if (!$admin) {return $mapping}
        $c=@(Get-SmbConnection | Where-Object { $_.ServerName -eq '127.0.0.1' -and $_.ShareName -eq $share })
        if ($c.Count -ne 1 -or !$c[0].Encrypted -or $c[0].Dialect -notlike '3.*') {throw 'Missing encrypted SMB3 session'}
        return $mapping
    } catch {
        Remove-SmbMapping -InputObject $mapping -Force -Confirm:$false
        throw
    }
}
function Connect-Invite([string]$Invite,[string]$Drive) {
    $owner,$tag=$Invite.Split('.')
    $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $rights=[IO.Pipes.PipeAccessRights]::Read -bor [IO.Pipes.PipeAccessRights]::WriteData
    $client=[IO.Pipes.NamedPipeClientStream]::new('.', "lfs-$tag-$sid",$rights,[IO.Pipes.PipeOptions]::Asynchronous,[Security.Principal.TokenImpersonationLevel]::Identification,[IO.HandleInheritability]::None)
    try {
        $script:phase='open SID-restricted invitation'
        $client.Connect(2000)
        $script:phase='verify invitation owner'
        $acl=[IO.Pipes.PipesAclExtensions]::GetAccessControl($client)
        if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne $owner) {throw 'Unexpected SMB grant owner'}
        $script:phase='authenticate Windows SID'
        $client.WriteByte(1)
        $client.Flush()
        $reader=[IO.StreamReader]::new($client)
        $line=$reader.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(4)).GetAwaiter().GetResult()
        if (!$line) {throw 'SMB invitation denied'}
        $client.WriteByte(1)
        $client.Flush()
        $port,$role,$password=$line.Split(' ')
    } finally { $client.Dispose() }
    if ($role -notin 'reader','writer') {throw 'Unexpected SMB role'}
    $null=Mount-Drive $Drive $tag $role ([ushort]$port) $password
    return "joined $Drive backend=smb role=$role"
}
function Disconnect-Invite([string]$Invite,[string]$Drive) {
    $tag=$Invite.Split('.')[1]
    $m=Get-SmbMapping -LocalPath $Drive
    if ($m.RemotePath -notin "\\127.0.0.1\lfs-$tag-reader","\\127.0.0.1\lfs-$tag-writer") {throw 'Not this invitation'}
    Remove-SmbMapping -InputObject $m -Force -Confirm:$false
    return "left $Drive"
}
