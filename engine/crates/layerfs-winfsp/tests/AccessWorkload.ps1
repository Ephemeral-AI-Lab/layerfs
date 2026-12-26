# One explicitly protected file and sixteen metadata changes. Use the
# DACL-only overload in both PowerShell editions and check the persisted ACEs.
$principal=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
function New-LabAccessRules {
    $sd=[Security.AccessControl.FileSecurity]::new()
    $sd.SetSecurityDescriptorSddlForm("D:P(A;;FA;;;$principal)(A;;FR;;;SY)",'Access')
    return $sd
}
function Get-LabPaths([string]$Base) {
    for ($i=0;$i -lt 16;$i++) { Join-Path $Base ("d{0:D2}\f007.bin" -f $i) }
}
function Write-LabProtected([string]$Base,[byte[]]$Payload) {
    $new=Join-Path $Base 'd00\saved.bin'
    $rules=New-LabAccessRules
    $handle=if ($PSVersionTable.PSEdition -eq 'Desktop') {
        [IO.FileStream]::new($new,'CreateNew','FullControl','None',4096,'None',$rules)
    } else {
        [IO.FileSystemAclExtensions]::Create([IO.FileInfo]::new($new),'CreateNew','FullControl','None',4096,'None',$rules)
    }
    try { $handle.Write($Payload,0,$Payload.Length) } finally { $handle.Dispose() }
    foreach ($file in Get-LabPaths $Base) {
        $rules=New-LabAccessRules
        if ($PSVersionTable.PSEdition -eq 'Desktop') { [IO.File]::SetAccessControl($file,$rules) }
        else { [IO.FileSystemAclExtensions]::SetAccessControl([IO.FileInfo]::new($file),$rules) }
    }
}
function Confirm-LabProtected([string]$Base) {
    $paths=@(Get-LabPaths $Base)
    if ($paths.Count -ne 16) {throw 'affected files'}
    $paths+=Join-Path $Base 'd00\saved.bin'
    foreach ($file in $paths) {
        $acl=Get-Acl -LiteralPath $file
        $aces=$acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
        $allowed=@{ $principal=0x1f01ff; 'S-1-5-18'=0x120089 }
        if (!$acl.AreAccessRulesProtected -or $aces.Count -ne 2) {throw "DACL $file"}
        foreach ($ace in $aces) {
            $key=$ace.IdentityReference.Value
            if ($ace.IsInherited -or $ace.AccessControlType -ne 'Allow' -or
                $ace.InheritanceFlags -ne 'None' -or $ace.PropagationFlags -ne 'None' -or
                !$allowed.ContainsKey($key) -or [int]$ace.FileSystemRights -ne $allowed[$key]) {
                throw "unexpected ACE $file"
            }
            $allowed.Remove($key)
        }
        if ($allowed.Count) {throw "missing ACE $file"}
    }
    'DACL protected=17 ownerFull=17 systemRead=17'
}
