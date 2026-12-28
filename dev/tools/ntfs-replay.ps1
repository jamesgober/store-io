# Crash states of NTFS (tests/crash.rs): Windows' own iSCSI initiator mounts a
# disk of ours (logdisk/) that logs its writes and flushes, a workload runs on
# it, and the disk then becomes every state a power cut could have left.
#
# Starts the iSCSI service, adds a disk and formats it: for a CI machine, never
# for one somebody uses. Refuses to run outside GitHub Actions.
param(
    # The workload: store, files, full (a store that never grows, its
    # neighbours busy), probe (flush sharing), or rename (what a rename over a
    # file leaves).
    [Parameter(Mandatory)][ValidateSet('store', 'files', 'full', 'probe', 'rename')][string]$Work,
    # At most this many states of each run of cached writes.
    [int]$Subsets = 16,
    [int]$Mib = 512,
    # Another number, other states; for rename, the half of the ways checked (0 or 1).
    [int]$Seed = 0,
    # A directory with an earlier run's log.img and acks (store, files or
    # full): no workload, only the states before entry $Only of that
    # recording, with that run's -Subsets and -Seed.
    [string]$Recording,
    [int]$Only = -1
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -ne 'true') { throw 'only on a CI machine' }

$name = 'iqn.2026-12.local.store-io:log'
$control = '127.0.0.1:3261'
$w = "$env:RUNNER_TEMP\$Work"
New-Item -ItemType Directory $w | Out-Null
# The disk's own log: of nothing, where a recording is looked at.
$log = if ($Recording) { "$w\none.img" } else { "$w\log.img" }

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
    "--mib $Mib --log $log --trace $w\trace.txt"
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
    if ($Recording) {
        if ($Work -in 'probe', 'rename' -or $Only -lt 0) { throw 'a recording of these is not read' }
        Set-Disk -Number $n -IsOffline $true
        if ((Order 'close') -ne 'closed') { throw 'the log did not close' }
        $env:STORE_IO_CRASH_DM = $control
        $env:STORE_IO_CRASH_DISK = "$n"
        $env:STORE_IO_CRASH_LETTER = 'S'
        $env:STORE_IO_CRASH_LOG = "$Recording\log.img"
        $env:STORE_IO_CRASH_ACKS = "$Recording\acks"
        $env:STORE_IO_CRASH_SIZE = "$($Mib * 1MB)"
        $env:STORE_IO_CRASH_MNT = 'S:\'
        $env:STORE_IO_CRASH_WORK = $w
        $env:STORE_IO_CRASH_FS = 'ntfs'
        $env:STORE_IO_CRASH_SUBSETS = "$Subsets"
        $env:STORE_IO_CRASH_SEED = "$Seed"
        $env:STORE_IO_CRASH_ONLY = "$Only"
        Phase crash_phase_subsets
        "over after $($clock.Elapsed.TotalSeconds) s"
        return
    }
    if ($disk.IsOffline) { Set-Disk -Number $n -IsOffline $false }
    Initialize-Disk -Number $n -PartitionStyle GPT
    New-Partition -DiskNumber $n -UseMaximumSize -DriveLetter S | Out-Null
    Format-Volume -DriveLetter S -FileSystem NTFS | Out-Null
    fsutil fsinfo ntfsinfo S:
    "disk $n ready after $($clock.Elapsed.TotalSeconds) s"

    $env:STORE_IO_CRASH_DM = $control
    $env:STORE_IO_CRASH_DISK = "$n"
    if ($Work -in 'probe', 'rename') {
        $env:STORE_IO_FLUSH_DM = $control
        $env:STORE_IO_FLUSH_DIR = 'S:\'
        Phase $(if ($Work -eq 'probe') { 'flush_probe_write' } else { 'renames::rename_probe_write' })
    } else {
        $env:STORE_IO_CRASH_DIR = 'S:\'
        $env:STORE_IO_CRASH_ACKS = "$w\acks"
        Phase @{ store = 'crash_phase_write'; files = 'crash_phase_files_write'; full = 'crash_phase_full_write' }[$Work]
        if ((Get-Item "$w\acks").Length -eq 0) { throw 'nothing was acknowledged' }
    }
    "workload over after $($clock.Elapsed.TotalSeconds) s; $(Order 'counts')"
    Set-Disk -Number $n -IsOffline $true
    if ((Order 'close') -ne 'closed') { throw 'the log did not close' }

    # A write the initiator split or a flag it dropped would show here.
    Get-Content "$w\trace.txt" | Where-Object { $_ -match '^scsi (..)(..)' } |
        ForEach-Object {
            $op = $Matches[1]
            $fua = if ($Matches[1] -in '2a', '8a' -and ([Convert]::ToInt32($Matches[2], 16) -band 8)) { ' durable' } else { '' }
            # A flush sent while a write had no answer yet does not cover it.
            $early = if ($Matches[1] -in '35', '91' -and $_ -match 'beside others$') { ' beside others' } else { '' }
            "$op$fua$early$(if ($_ -match 'REFUSED .*') { ' ' + $Matches[0] })"
        } | Group-Object | Sort-Object Count -Descending |
        Format-Table Count, Name -AutoSize | Out-Host

    if ($Work -in 'probe', 'rename') {
        $env:STORE_IO_FLUSH_LOG = "$w\log.img"
        $env:STORE_IO_FLUSH_SIZE = "$($Mib * 1MB)"
        $env:STORE_IO_FLUSH_MNT = 'S:\'
        $env:STORE_IO_FLUSH_WORK = $w
        $env:STORE_IO_FLUSH_FS = 'ntfs'
        $env:STORE_IO_FLUSH_HALF = "$Seed"
        Phase $(if ($Work -eq 'probe') { 'flush_probe_replay' } else { 'renames::rename_probe_replay' })
    } else {
        $env:STORE_IO_CRASH_LOG = "$w\log.img"
        $env:STORE_IO_CRASH_SIZE = "$($Mib * 1MB)"
        $env:STORE_IO_CRASH_MNT = 'S:\'
        $env:STORE_IO_CRASH_WORK = $w
        $env:STORE_IO_CRASH_FS = 'ntfs'
        $env:STORE_IO_CRASH_SUBSETS = "$Subsets"
        $env:STORE_IO_CRASH_SEED = "$Seed"
        Phase crash_phase_replay
        "every state after $($clock.Elapsed.TotalSeconds) s"
        Phase crash_phase_subsets
    }
    "over after $($clock.Elapsed.TotalSeconds) s"
} finally {
    if (-not $server.HasExited) { $server.Kill() }
}
