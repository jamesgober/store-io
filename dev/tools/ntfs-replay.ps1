# Crash states of NTFS (tests/crash.rs): Windows' own iSCSI initiator mounts a
# disk of ours (logdisk/) that logs its writes and flushes, a workload runs on
# it, and the disk then becomes every state a power cut could have left.
#
# Starts the iSCSI service, adds a disk and formats it: for a CI machine, never
# for one somebody uses. Refuses to run outside GitHub Actions.
param(
    # The workload: store, files, full (a store that never grows, its
    # neighbours busy), swaps (the old store kept and not), probe (flush sharing), or
    # rename (what a rename over a file leaves).
    [Parameter(Mandatory)][ValidateSet('store', 'files', 'full', 'swaps', 'probe', 'rename', 'compare')][string]$Work,
    # At most this many states of each run of cached writes.
    [int]$Subsets = 16,
    [int]$Mib = 512,
    # Another number, other states.
    [int]$Seed = 0
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -ne 'true') { throw 'only on a CI machine' }

$name = 'iqn.2026-12.local.store-io:log'
$control = '127.0.0.1:3261'
$w = "$env:RUNNER_TEMP\$Work"
New-Item -ItemType Directory $w | Out-Null

function Order($line) {
    $c = [Net.Sockets.TcpClient]::new('127.0.0.1', 3261)
    try {
        $s = $c.GetStream()
        $out = [IO.StreamWriter]::new($s)
        $in = [IO.StreamReader]::new($s)
        $out.WriteLine($line)
        $out.Flush()
        $in.ReadLine()
    } finally { $c.Close() }
}

function Phase($test) {
    # Shown as it comes: a failure ends the script here.
    cargo test --test crash -- --ignored --exact $test --nocapture 2>&1 |
        ForEach-Object { "$_" } | Tee-Object -Variable said | Out-Host
    # A name that matches no test passes silently.
    if (-not ($said -match '1 passed')) { throw "$test did not run" }
}

$server = Start-Process -PassThru -NoNewWindow logdisk\target\release\logdisk.exe `
    "--mib $Mib --log $w\log.img --trace $w\trace.txt"
$clock = [Diagnostics.Stopwatch]::StartNew()
try {
    foreach ($i in 1..100) {
        try { Order 'counts' | Out-Null; break } catch { Start-Sleep -Milliseconds 100 }
    }
    Set-Service MSiSCSI -StartupType Manual
    Start-Service MSiSCSI
    New-IscsiTargetPortal -TargetPortalAddress 127.0.0.1 -TargetPortalPortNumber 3260 | Out-Null
    Connect-IscsiTarget -NodeAddress $name -TargetPortalAddress 127.0.0.1 -TargetPortalPortNumber 3260 | Out-Null
    $disk = $null
    foreach ($i in 1..100) {
        $disk = Get-Disk | Where-Object SerialNumber -like 'SIO0001*'
        if ($disk) { break }
        Start-Sleep -Milliseconds 100
    }
    if (-not $disk -or $disk.BusType -ne 'iSCSI' -or $disk.PartitionStyle -ne 'RAW') {
        throw 'our disk is not there, or not empty'
    }
    $n = $disk.Number
    if ($disk.IsOffline) { Set-Disk -Number $n -IsOffline $false }
    if ($Work -eq 'compare') {
        Initialize-Disk -Number $n -PartitionStyle GPT
        New-Partition -DiskNumber $n -UseMaximumSize -DriveLetter S | Out-Null
        Format-Volume -DriveLetter S -FileSystem NTFS | Out-Null
        # Windows' own virtual disk, of the same size.
        "create vdisk file=$w\own.vhdx maximum=$Mib type=fixed", 'attach vdisk' | Set-Content "$w\dp.txt"
        diskpart /s "$w\dp.txt" | Out-Host
        $v = $null
        foreach ($i in 1..100) {
            $v = Get-Disk | Where-Object { $_.PartitionStyle -eq 'RAW' -and $_.Size -eq $Mib * 1MB }
            if ($v) { break }
            Start-Sleep -Milliseconds 100
        }
        if ($v.IsOffline) { Set-Disk -Number $v.Number -IsOffline $false }
        Initialize-Disk -Number $v.Number -PartitionStyle GPT
        New-Partition -DiskNumber $v.Number -UseMaximumSize -DriveLetter V | Out-Null
        Format-Volume -DriveLetter V -FileSystem NTFS | Out-Null
        Get-Disk | Format-Table Number, FriendlyName, BusType, Size, PartitionStyle -AutoSize | Out-Host
        & dev/tools/disk-told.ps1 -Disks (Get-Disk).Number
        foreach ($t in 'crash_phase_write', 'crash_phase_files_write') {
            "before ${t}: $(Order 'counts')"
            & dev/tools/disk-asked.ps1 -Letter S -Test $t -Dm $control
            "after ${t}: $(Order 'counts')"
            & dev/tools/disk-asked.ps1 -Letter V -Test $t
            & dev/tools/disk-asked.ps1 -Letter D -Test $t
        }
        return
    }
    $env:STORE_IO_CRASH_DM = $control
    $env:STORE_IO_CRASH_DISK = "$n"
    Set-Disk -Number $n -IsOffline $true
    if ((Order 'close') -ne 'closed') { throw 'the log did not close' }
    $r = "$env:RUNNER_TEMP\recorded"
    $env:STORE_IO_CRASH_LOG = "$r\log.img"
    $env:STORE_IO_CRASH_ACKS = "$r\acks"
    $env:STORE_IO_CRASH_SIZE = "$($Mib * 1MB)"
    $env:STORE_IO_CRASH_MNT = 'S:\'
    $env:STORE_IO_CRASH_WORK = $w
    $env:STORE_IO_CRASH_FS = 'ntfs'
    $env:STORE_IO_CRASH_SUBSETS = "$Subsets"
    $env:STORE_IO_CRASH_SEED = "$Seed"
    $env:STORE_IO_CRASH_ONLY = '2370'
    Phase crash_phase_subsets
    "over after $($clock.Elapsed.TotalSeconds) s"
} finally {
    if (-not $server.HasExited) { $server.Kill() }
}
