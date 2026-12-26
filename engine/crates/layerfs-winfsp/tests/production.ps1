# Part of the bounded verify-cli child. Each check owns a new project.
param([switch]$NetworkVolume)
$project='jobs'
$volume=@()
if ($NetworkVolume) {
    $project='netjobs'
    $volume+='--network-volume'
}
Add-Type -Path "$PSScriptRoot\NameChange.cs"
function Confirm-OpenNames([string]$Folder) {
    foreach ($op in 'remove','replace') {
        $old="$Folder\$op.txt"
        $tmp="$Folder\incoming.tmp"
        [IO.File]::WriteAllText($old,'old-handle')
        $held=[IO.FileStream]::new($old,'Open','ReadWrite','ReadWrite,Delete',1)
        try {
            if ($op -eq 'remove') {
                $rc=[NameChange]::Apply($old,'')
                Assert-Native ($rc -eq 0 -and ![IO.File]::Exists($old)) "POSIX remove $rc"
                [IO.File]::WriteAllText($old,'reused')
            } else {
                [IO.File]::WriteAllText($tmp,'replacement')
                $rc=[NameChange]::Apply($tmp,$old)
                Assert-Native ($rc -eq 0 -and ![IO.File]::Exists($tmp)) "POSIX replace $rc"
            }
            Assert-Native ($held.Length -eq 10 -and $held.ReadByte() -eq 111) 'old handle retargeted'
            $held.Position=0
            $held.WriteByte(42)
            $held.Flush()
            $held.Position=0
            Assert-Native ($held.ReadByte() -eq 42) 'orphan lost its own write'
        } finally { $held.Dispose() }
    }
    Assert-Native ([IO.File]::ReadAllText("$Folder\remove.txt") -ceq 'reused') 'delete name reuse'
    Assert-Native ([IO.File]::ReadAllText("$Folder\replace.txt") -ceq 'replacement') 'open destination replacement'
}
function Confirm-Products {
    Assert-Native ((Get-FileHash "$Drive\blocks").Hash -ceq $checksum) 'concurrent output changed'
    Assert-Native ([IO.Directory]::GetDirectories("$Drive\") -ccontains "$Drive\Build") 'directory spelling'
    Assert-Native ([IO.Directory]::GetFiles("$Drive\Build") -ccontains "$Drive\Build\Note.MD") 'file spelling'
    Assert-Native ([IO.File]::ReadAllText("$Drive\bUild\NOTE.md") -ceq 'old') 'case lookup'
    Assert-Native ([IO.File]::ReadAllText("$Drive\remove.txt") -ceq 'reused') 'removed binding returned'
    Assert-Native ([IO.File]::ReadAllText("$Drive\replace.txt") -ceq 'replacement') 'replaced bytes'
    Assert-Native ([IO.File]::ReadAllText("$Drive\Build\moved") -ceq 'abZdef') 'mapping did not follow rename'
    Assert-Native ([IO.File]::ReadAllText("$Drive\Build\mapped") -ceq 'recreated') 'mapped write hit new file'
    Assert-Native ([IO.File]::ReadAllText("$Drive\Build\current") -ceq 'updated') 'replace result'
    Assert-Native ([IO.File]::ReadAllText("$Drive\Build\backup") -ceq 'prior') 'replace backup'
}
$control=[IO.Directory]::CreateDirectory("$root\ntfs-control-$project").FullName
Confirm-OpenNames $control
$inputDir=[IO.Directory]::CreateDirectory("$root\$project").FullName
[IO.File]::WriteAllText("$inputDir\lower",'initial')
$null=Invoke-LayerCommand project init local/$project $inputDir
$active=$null
try {
    $null=Invoke-LayerCommand workspace mount local/$project work --host --path $Drive --name jobs --ignore-case @volume
    $active='host:jobs'
    Confirm-OpenNames $Drive
    $checksum=& "$PSScriptRoot\concurrent.ps1" -Path "$Drive\blocks"
    $null=[IO.Directory]::CreateDirectory("$Drive\build")
    [IO.File]::WriteAllText("$Drive\build\note.md",'old')
    [IO.File]::Move("$Drive\BUILD\note.md","$Drive\build\Note.MD")
    [IO.Directory]::Move("$Drive\build","$Drive\Build")
    $dir="$Drive\Build"
    [IO.File]::WriteAllText("$dir\mapped",'abcdef')
    $stream=[IO.FileStream]::new("$Drive\BUILD\MAPPED",'Open','ReadWrite','ReadWrite,Delete')
    $map=[IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile($stream,[System.Management.Automation.Language.NullString]::Value,0,'ReadWrite','None',$false)
    $view=$map.CreateViewAccessor()
    $map.Dispose()
    try {
        [IO.File]::Move("$dir\mapped","$dir\moved")
        [IO.File]::WriteAllText("$dir\mapped",'recreated')
        # An unrelated directory with an equally long name must not
        # retarget the path used to drain this writable mapping.
        $null=[IO.Directory]::CreateDirectory("$Drive\other")
        [IO.Directory]::Move("$Drive\other","$Drive\unrelated")
        $view.Write(2,[byte]90)
        Confirm-Refusal 'busy' @('workspace','commit',$active)
        Confirm-Refusal 'busy' @('workspace','unmount',$active)
    } finally { $view.Dispose() }
    # The first call after view disposal must drain the new path.
    $null=Invoke-LayerCommand workspace commit $active -m 'Publish renamed mapping'
    $reader=[IO.FileStream]::new("$Drive\lower",'Open','Read','ReadWrite,Delete',1)
    try {
        Assert-Native ($reader.ReadByte() -eq 105) 'base read'
        Confirm-Refusal "busy.*sample_open_pid=$PID inode=[1-9]" @('workspace','unmount',$active)
        [IO.File]::WriteAllText("$Drive\lower",'changed')
        $reader.Position=0
        Assert-Native ($reader.ReadByte() -eq 99) 'reader pinned old content'
    } finally { $reader.Dispose() }
    [IO.File]::WriteAllText("$dir\current",'prior')
    [IO.File]::WriteAllText("$dir\staged",'updated')
    $watch=[IO.FileSystemWatcher]::new($dir)
    $eventId=[guid]::NewGuid().ToString()
    $null=Register-ObjectEvent -InputObject $watch -EventName Renamed -SourceIdentifier $eventId
    try {
        $watch.EnableRaisingEvents=$true
        [IO.File]::Replace("$dir\staged","$dir\current","$dir\backup")
        $evt=Wait-Event -SourceIdentifier $eventId -Timeout 5
        Assert-Native ($null -ne $evt -and $evt.SourceEventArgs.OldName -in 'current','staged' -and $evt.SourceEventArgs.Name -in 'backup','current') 'missing rename notification'
    } finally {
        $watch.Dispose()
        Unregister-Event -SourceIdentifier $eventId
        Remove-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
    }
    Confirm-Products
    $null=Invoke-LayerCommand workspace commit $active -m 'Replace with backup'
    Confirm-Clean $active
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    $null=Invoke-LayerCommand workspace mount local/$project work --host --path $Drive --name jobs2 --ignore-case @volume
    $active='host:jobs2'
    Confirm-Products
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    Write-Host "PASS $project POSIX unlink/replace, case rename, mapped rename, notifications and remount"
} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
