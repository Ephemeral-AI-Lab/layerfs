# Four independent processes, each holding its own handle during the barrier.
param([string]$Path,[string]$Token,[int]$Slot=-1)
$ErrorActionPreference='Stop'
$slots=4
$rounds=16
$size=4096
function Block([int]$Index) {
    $bytes=[byte[]]::new($size)
    [Random]::new(1217+$Index).NextBytes($bytes)
    return ,$bytes
}
if ($Slot -ge 0) {
    $go=[Threading.EventWaitHandle]::OpenExisting("$Token-go")
    $ready=[Threading.EventWaitHandle]::OpenExisting("$Token-$Slot")
    $file=[IO.FileStream]::new($Path,'Open','ReadWrite','ReadWrite',1)
    try {
        $conflict=$false
        try { $file.Lock(0,1) }
        catch [IO.IOException] { $conflict=($_.Exception.GetBaseException().HResult -band 65535) -eq 33 }
        if (!$conflict) { throw 'did not honor the other process byte-range lock' }
        $null=$ready.Set()
        if (!$go.WaitOne(20000)) { throw 'missed start signal' }
        for ($n=0; $n -lt $rounds; $n++) {
            $index=$n*$slots+$Slot
            $file.Position=$index*$size
            $file.Write((Block $index),0,$size)
            [IO.File]::WriteAllText("$Path.$Slot.tmp","$index")
            [IO.File]::Move("$Path.$Slot.tmp","$Path.$Slot",$true)
        }
    } finally { $file.Dispose(); $ready.Dispose(); $go.Dispose() }
    return
}

$token='LayerFSTest-'+[guid]::NewGuid().ToString('N')
$go=[Threading.EventWaitHandle]::new($false,'ManualReset',"$token-go")
$ready=@()
$children=@()
$held=[IO.FileStream]::new($Path,'CreateNew','ReadWrite','ReadWrite',1)
try {
    $held.SetLength($size*$slots*$rounds)
    $held.Lock(0,1)
    for ($i=0; $i -lt $slots; $i++) {
        $ready+=[Threading.EventWaitHandle]::new($false,'ManualReset',"$token-$i")
        $info=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
        $info.UseShellExecute=$false
        foreach ($arg in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Path',$Path,'-Token',$token,'-Slot',"$i")) {
            $info.ArgumentList.Add($arg)
        }
        $children+=[Diagnostics.Process]::Start($info)
    }
    $timer=[Diagnostics.Stopwatch]::StartNew()
    foreach ($event in $ready) {
        if (!$event.WaitOne([int][Math]::Max(0L,15000L-$timer.ElapsedMilliseconds))) { throw 'worker failed to reach lock barrier' }
    }
    $held.Unlock(0,1)
    $null=$go.Set()
    foreach ($child in $children) {
        if (!$child.WaitForExit([int][Math]::Max(0L,45000L-$timer.ElapsedMilliseconds)) -or $child.ExitCode) {
            throw 'writer failed or stalled'
        }
    }
} finally {
    $held.Dispose()
    foreach ($child in $children) {
        if (!$child.HasExited) { $child.Kill($true) }
        $child.Dispose()
    }
    foreach ($event in $ready) { $event.Dispose() }
    $go.Dispose()
}
$expected=[byte[]]::new($size*$slots*$rounds)
for ($n=0; $n -lt $slots*$rounds; $n++) { (Block $n).CopyTo($expected,$n*$size) }
$hash=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($expected))
if ((Get-FileHash $Path).Hash -cne $hash) { throw 'interleaved write corruption' }
for ($i=0; $i -lt $slots; $i++) {
    if ([IO.File]::Exists("$Path.$i.tmp") -or [IO.File]::ReadAllText("$Path.$i") -cne "$((($rounds-1)*$slots)+$i)") {
        throw 'unexpected final replacement'
    }
}
Write-Host "PASS $slots processes, byte-range lock conflicts, 64 interleaved blocks and 64 renames"
return $hash
