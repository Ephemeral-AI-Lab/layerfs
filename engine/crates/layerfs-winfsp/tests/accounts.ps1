# Called by the disposable guest harness, once per fresh account fixture.
$ErrorActionPreference='Stop'
if ($env:COMPUTERNAME -cne 'LFS1217LAB' -or (Get-CimInstance Win32_DiskDrive -Filter 'Index=0').Model -notlike 'QEMU HARDDISK*') {
    throw 'Requires the isolated QEMU guest'
}
$view="$lab\view"
$task=$null
$active=$false
function Account([string]$Role) {
    $name="Lfs$Role"
    $user=Get-LocalUser -Name $name
    $login="$env:COMPUTERNAME\$name"
    $folder=[IO.Directory]::CreateDirectory("$lab\$name-$([guid]::NewGuid())").FullName
    $null=icacls.exe $folder /grant ("{0}:(OI)(CI)M" -f $name)
    if ($LASTEXITCODE) { throw 'Cannot grant private result directory' }
    [pscustomobject]@{ Name=$name; Folder=$folder; Sid=$user.SID; Login=$login }
}
function Probe([string]$Role,$User) {
    $arguments="-NoProfile -NonInteractive -File $media\client.ps1 -Role $Role -Folder $($User.Folder) -Root $env:LAYERFS_ROOT"
    if ($Role -eq 'reader') {
        # Secondary Logon makes a new interactive logon in the console session.
        $info=[Diagnostics.ProcessStartInfo]::new("$PSHOME\powershell.exe",$arguments)
        $info.UseShellExecute=$false
        $info.CreateNoWindow=$true
        $info.UserName=$User.Name
        $info.Domain=$env:COMPUTERNAME
        $info.Password=$ReaderPassword
        $info.WorkingDirectory=$User.Folder
        $process=[Diagnostics.Process]::Start($info)
        if (!$process.WaitForExit(20000)) { $process.Kill(); throw 'console probe timeout' }
        Require ($process.ExitCode -eq 0) "console probe exit $($process.ExitCode)"
    } else {
        # The separate batch logon runs in the noninteractive session.
        $action=New-ScheduledTaskAction -Execute "$PSHOME\powershell.exe" -Argument $arguments -WorkingDirectory $User.Folder
        $credential=[pscredential]::new($User.Login,$WriterPassword)
        $settings=New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Seconds 25)
        if (Get-ScheduledTask -TaskName $User.Name -ErrorAction SilentlyContinue) { throw 'Task already exists' }
        $script:task=Register-ScheduledTask -TaskName $User.Name -Action $action -Settings $settings `
            -User $User.Login -Password $credential.GetNetworkCredential().Password -RunLevel Limited
        Start-ScheduledTask -InputObject $script:task
        $limit=[DateTime]::UtcNow.AddSeconds(25)
        while (![IO.File]::Exists("$($User.Folder)\result.json")) {
            if ([DateTime]::UtcNow -gt $limit) { throw "batch probe timeout $((Get-ScheduledTaskInfo -TaskName $User.Name).LastTaskResult)" }
            Start-Sleep -Milliseconds 200
        }
    }
    $raw=[IO.File]::ReadAllText("$($User.Folder)\result.json")
    Report "$Role $raw"
    $r=$raw|ConvertFrom-Json
    Require ($r.Sid -eq $User.Sid.Value -and !$r.Admin -and $r.Logon) "unexpected $Role token"
    Require ($r.read -eq 'ok' -and $r.private -eq 'denied' -and $r.endpoint -eq 'denied' -and $r.store -eq 'denied') "unexpected $Role isolation"
    $expected=if ($Role -eq 'reader') {'denied'} else {'ok'}
    Require ($r.write -eq $expected -and $r.create -eq $expected) "unexpected $Role edit"
    return $r
}
try {
    Start-Service seclogon
    $reader=Account reader
    $writer=Account writer
    $null=Layer workspace mount lab/proj work --host --name access --path $view --ignore-case
    $active=$true
    [IO.File]::WriteAllText("$view\owner.txt",'private')
    $null=[IO.Directory]::CreateDirectory("$view\team")
    $acl=Get-Acl -LiteralPath "$view\team"
    $acl.SetAccessRuleProtection($true,$false)
    $ownerSid=[Security.Principal.WindowsIdentity]::GetCurrent().User
    foreach ($rule in @(@($ownerSid,'FullControl','Allow'),@($reader.Sid,'ReadAndExecute','Allow'),@($reader.Sid,'Write','Deny'),@($writer.Sid,'Modify','Allow'))) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($rule[0],$rule[1],'ContainerInherit,ObjectInherit','None',$rule[2]))
    }
    Set-GuestAccess ([IO.DirectoryInfo]::new("$view\team")) $acl
    [IO.File]::WriteAllText("$view\team\data.txt",'written')
    $null=Layer workspace commit host:access -m 'Two local principals'
    $null=Layer workspace unmount host:access
    $active=$false
    $null=Layer workspace mount lab/proj work --host --name access --path $view --ignore-case
    $active=$true
    foreach ($path in 'mount-access.endpoint','store-lab\store.sqlite') {
        Require ([IO.File]::Exists("$env:LAYERFS_ROOT\LayerFS-native\$path")) "missing control $path"
    }
    $a=Probe reader $reader
    $b=Probe writer $writer
    Require ($a.Logon -ne $b.Logon -and $a.Session -ne $b.Session -and $a.Sid -ne $b.Sid) 'expected independent sessions'
    Require ([IO.File]::ReadAllText("$view\team\data.txt") -ceq 'writer') 'write lost'
    Require (![IO.File]::Exists("$view\team\reader.txt") -and [IO.File]::ReadAllText("$view\team\writer.txt") -ceq 'writer') 'create isolation'
    $writerAcl=Get-Acl -LiteralPath "$view\team\writer.txt"
    Require ($writerAcl.GetOwner([Security.Principal.SecurityIdentifier]).Value -eq $writer.Sid.Value) 'wrong creator SID'
    $inherited=$writerAcl.GetAccessRules($false,$true,[Security.Principal.SecurityIdentifier])
    Require (@($inherited | Where-Object { $_.IdentityReference.Value -eq $reader.Sid.Value -and $_.AccessControlType -eq 'Deny' }).Count -gt 0) 'missing inherited deny'
    Report 'PASS two logon users and distinct Windows sessions'
} finally {
    if ($active) { $null=Layer workspace unmount host:access --force --discard }
    if ($task) { Unregister-ScheduledTask -TaskName $task.TaskName -Confirm:$false }
}
