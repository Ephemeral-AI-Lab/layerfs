param([ValidateSet('reader','writer')][string]$Role,[string]$Folder,[string]$Root)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -cne 'LFS1217LAB') { throw 'Only for the isolated test image' }
$drive='C:\LFS1217\view'
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
$report=[ordered]@{
    User=$identity.Name
    Sid=$identity.User.Value
    Session=(Get-Process -Id $PID).SessionId
    Logon=(whoami.exe /logonid | Select-String 'S-1-5-5-\d+-\d+').Matches.Value
    Admin=([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}
function Outcome([scriptblock]$Operation) {
    try { & $Operation; return 'ok' }
    catch [UnauthorizedAccessException] { return 'denied' }
    catch { return $_.Exception.GetBaseException().Message }
}
$report.read=Outcome {
    if ([IO.File]::ReadAllText("$drive\team\data.txt") -cne 'written') { throw 'wrong shared bytes' }
}
$report.write=Outcome {
    [IO.File]::WriteAllText("$drive\team\data.txt",$Role)
}
$report.create=Outcome {
    [IO.File]::WriteAllText("$drive\team\$Role.txt",$Role)
}
$report.private=Outcome {
    $null=[IO.File]::ReadAllText("$drive\owner.txt")
}
$report.endpoint=Outcome {
    $null=[IO.File]::ReadAllText("$Root\LayerFS-native\mount-access.endpoint")
}
$report.store=Outcome {
    $s=[IO.File]::Open("$Root\LayerFS-native\store-lab\store.sqlite",'Open','Read','ReadWrite')
    $s.Dispose()
}
[IO.File]::WriteAllText("$Folder\result.tmp",($report|ConvertTo-Json -Compress))
[IO.File]::Move("$Folder\result.tmp","$Folder\result.json")
