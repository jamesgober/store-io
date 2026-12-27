# Crash states of NTFS (tests/crash.rs): Windows' own iSCSI initiator mounts a
# disk of ours (logdisk/) that logs its writes and flushes, a workload runs on
# it, and the disk then becomes every state a power cut could have left.
#
# Starts the iSCSI service, adds a disk and formats it: for a CI machine, never
# for one somebody uses. Refuses to run outside GitHub Actions.
param(
    # The workload: store, files, or probe (flush sharing).
    [Parameter(Mandatory)][ValidateSet('store', 'files', 'probe')][string]$Work,
    # At most this many states of each run of cached writes.
    [int]$Subsets = 16,
    [int]$Mib = 512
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
    Initialize-Disk -Number $n -PartitionStyle GPT
    New-Partition -DiskNumber $n -UseMaximumSize -DriveLetter S | Out-Null
    Format-Volume -DriveLetter S -FileSystem NTFS | Out-Null
    fsutil fsinfo ntfsinfo S:
    "disk $n ready after $($clock.Elapsed.TotalSeconds) s"

    $env:STORE_IO_CRASH_DM = $control
    $env:STORE_IO_CRASH_DISK = "$n"
    if ($Work -eq 'probe') {
        $env:STORE_IO_FLUSH_DM = $control
        $env:STORE_IO_FLUSH_DIR = 'S:\'
        Phase flush_probe_write
    } else {
        $env:STORE_IO_CRASH_DIR = 'S:\'
        $env:STORE_IO_CRASH_ACKS = "$w\acks"
        Phase $(if ($Work -eq 'files') { 'crash_phase_files_write' } else { 'crash_phase_write' })
        if ((Get-Item "$w\acks").Length -eq 0) { throw 'nothing was acknowledged' }
    }
    "workload over after $($clock.Elapsed.TotalSeconds) s; $(Order 'counts')"
    Set-Disk -Number $n -IsOffline $true
    if ((Order 'close') -ne 'closed') { throw 'the log did not close' }

    # A write the initiator split or a flag it dropped would show here.
    Get-Content "$w\trace.txt" | Where-Object { $_ -match '^scsi (..)(..)' } |
        ForEach-Object {
            $fua = if ($Matches[1] -in '2a', '8a' -and ([Convert]::ToInt32($Matches[2], 16) -band 8)) { ' durable' } else { '' }
            "$($Matches[1])$fua$(if ($_ -match 'REFUSED .*') { ' ' + $Matches[0] })"
        } | Group-Object | Sort-Object Count -Descending |
        Format-Table Count, Name -AutoSize | Out-Host

    if ($Work -eq 'probe') {
        $env:STORE_IO_FLUSH_LOG = "$w\log.img"
        $env:STORE_IO_FLUSH_SIZE = "$($Mib * 1MB)"
        $env:STORE_IO_FLUSH_MNT = 'S:\'
        $env:STORE_IO_FLUSH_WORK = $w
        $env:STORE_IO_FLUSH_FS = 'ntfs'
        Phase flush_probe_replay
    } else {
        $env:STORE_IO_CRASH_LOG = "$w\log.img"
        $env:STORE_IO_CRASH_SIZE = "$($Mib * 1MB)"
        $env:STORE_IO_CRASH_MNT = 'S:\'
        $env:STORE_IO_CRASH_WORK = $w
        $env:STORE_IO_CRASH_FS = 'ntfs'
        $env:STORE_IO_CRASH_SUBSETS = "$Subsets"
        Phase crash_phase_replay
        "every state after $($clock.Elapsed.TotalSeconds) s"
        try { Phase crash_phase_subsets } catch {
            # What NTFS itself said of the states it mounted.
            Get-WinEvent -MaxEvents 4000 -FilterHashtable @{ LogName = 'System'; ProviderName = 'Ntfs', 'Microsoft-Windows-Ntfs' } |
                Where-Object Level -in 1, 2, 3 | Sort-Object TimeCreated |
                Select-Object -Last 40 | ForEach-Object { "$($_.TimeCreated) $($_.Id) $($_.Message)" } | Out-Host
            # Every write and flush as Windows sent it.
            Get-Content "$w\trace.txt" | Where-Object { $_ -match '^scsi (2a|8a|35|91)(..)(.{8})' } | ForEach-Object {
                $m = $Matches; $how = $_ -replace '^.*; ', ''
                if ($m[1] -in '35', '91') { "flush $($m[2]) ($how)" } else {
                    $_ -match 'expects (\d+)' | Out-Null
                    $fua = if ([Convert]::ToInt32($m[2], 16) -band 8) { ' durable' } else { '' }
                    "write $([Convert]::ToInt64($m[3], 16) * 512)+$($Matches[1])$fua ($how)"
                }
            } | Out-Host
            throw
        }
    }
    "over after $($clock.Elapsed.TotalSeconds) s"
} finally {
    if (-not $server.HasExited) { $server.Kill() }
}
