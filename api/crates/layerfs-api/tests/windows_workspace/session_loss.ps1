# Test fixture embedded only in the opt-in windows_workspace test.
$ErrorActionPreference = 'Stop'
$ownerId = [uint32]$env:LAYERFS_TEST_OWNER_PID
$serviceId = [uint32]$env:LAYERFS_TEST_CHILD_PID
if (!$ownerId -or !$serviceId) { throw 'Missing test process identity' }
$owner = [Diagnostics.Process]::GetProcessById($ownerId)
$service = [Diagnostics.Process]::GetProcessById($serviceId)
try {
    # Pin the two process objects through the authenticated status check.
    # The test controller witnesses its own child and owns both pipes.
    $null = $owner.SafeHandle
    $null = $service.SafeHandle
    $actor = [Diagnostics.Process]::GetCurrentProcess()
    $exe = Join-Path ([IO.Path]::GetDirectoryName($owner.MainModule.FileName)) 'layerfs-service.exe'
    if ($owner.ProcessName -notmatch '^windows_workspace(-[0-9a-f]+)?$' -or
        ![Console]::IsInputRedirected -or ![Console]::IsOutputRedirected -or
        $actor.SessionId -ne $owner.SessionId -or $service.SessionId -ne $owner.SessionId -or
        $exe -ne $env:LAYERFS_TEST_DAEMON -or $service.MainModule.FileName -ne $exe -or
        $owner.StartTime -gt $service.StartTime -or $service.StartTime -gt $actor.StartTime -or
        $owner.HasExited -or $service.HasExited) {
        throw 'Test service identity not established'
    }
    [Console]::WriteLine("pinned $ownerId $serviceId")
    if ([Console]::ReadLine() -cne "interrupt $serviceId" -or $owner.HasExited -or $service.HasExited) {
        throw 'No live test controller confirmation'
    }
    $service.Kill()
    if (!$service.WaitForExit(3000) -or $service.ExitCode -eq 0) {
        throw 'Abnormal test service exit not confirmed'
    }
} finally {
    $service.Dispose()
    $owner.Dispose()
}
