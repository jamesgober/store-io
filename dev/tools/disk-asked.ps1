# What Windows asks of a disk while a workload of tests/crash.rs runs in a new
# directory of its volume: every read, write and flush the disk completed.
param([Parameter(Mandatory)][string]$Letter, [Parameter(Mandatory)][string]$Test, [string]$Dm)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$n = (Get-Partition -DriveLetter $Letter).DiskNumber
$d = Get-CimInstance Win32_DiskDrive | Where-Object Index -eq $n
$part = (Get-Partition -DriveLetter $Letter).Offset
$cluster = (Get-CimInstance Win32_Volume | Where-Object DriveLetter -eq "${Letter}:").BlockSize
$sector = $d.BytesPerSector
"ASKED ${Letter}: disk $n $($d.Model) port $($d.SCSIPort) bus $($d.SCSIBus) target $($d.SCSITargetId) lun $($d.SCSILogicalUnit), partition at $part, cluster $cluster, sector $sector"
$dir = "${Letter}:\asked-$(Get-Random)"
New-Item -ItemType Directory $dir | Out-Null
$etl = "$env:RUNNER_TEMP\asked-$Letter-$(Get-Random).etl"
$env:STORE_IO_CRASH_DIR = $dir
$env:STORE_IO_CRASH_ACKS = "$etl.acks"
$env:STORE_IO_CRASH_DM = $Dm
if (-not $Dm) { Remove-Item env:STORE_IO_CRASH_DM -ErrorAction SilentlyContinue }
$exe = Get-ChildItem target\debug -Recurse -Filter 'crash-*.exe' | Sort-Object LastWriteTime | Select-Object -Last 1
logman create trace asked -ets -o $etl -p Microsoft-Windows-Kernel-Disk 0xffffffffffffffff 0xff -nb 256 512 -bs 1024 | Out-Host
logman update trace asked -ets -p Microsoft-Windows-Disk 0xffffffffffffffff 0xff | Out-Host
# Ten writes that ask to be durable, by us: do they arrive as such?
$f = [IO.FileStream]::new("$dir\own", 'Create', 'ReadWrite', 'None', 4096, [IO.FileOptions]::WriteThrough)
$b = [byte[]]::new(4096)
foreach ($i in 1..10) { $f.Write($b, 0, 4096); $f.Flush() }
$f.Close()
Start-Sleep 1
$between = Get-Date
& $exe.FullName --ignored --exact $Test --nocapture 2>&1 | Select-Object -Last 3 | Out-Host
Start-Sleep 1
logman stop asked -ets | Out-Host

$all = @(Get-WinEvent -Path $etl -Oldest -ErrorAction SilentlyContinue)
$by = { "$($_.ProviderName -replace 'Microsoft-Windows-') $($_.Id)" }
"ASKED ${Letter}: events: $(($all | Group-Object $by | Sort-Object Count -Descending | Select-Object -First 14 | ForEach-Object { "$($_.Name) x $($_.Count)" }) -join ', ')"
# Flushes the file system sent to the disk's driver, and those it sent on.
$mine = @($all | Where-Object { $_.ProviderName -eq 'Microsoft-Windows-Disk' -and $_.Properties[0].Value -eq $n })
"ASKED ${Letter}: the disk's driver: $(($mine | Group-Object Id | ForEach-Object { "$($_.Name) x $($_.Count)" }) -join ', ')"
$mine | Where-Object Id -in 201, 210, 211 | Group-Object { "$($_.Id) command $($_.Properties[3].Value)" } | ForEach-Object { "ASKED ${Letter}:   $($_.Name) x $($_.Count)" }
$freq = [Diagnostics.Stopwatch]::Frequency
$ops = @(foreach ($e in $all) {
    if ($e.ProviderName -ne 'Microsoft-Windows-Kernel-Disk' -or $e.Properties[0].Value -ne $n) { continue }
    $p = $e.Properties
    $kind = switch ($e.Id) { 10 { 'read' } 11 { 'write' } 14 { 'flush' } default { "$($e.Id)" } }
    $took = if ($e.Id -eq 14) { [long]$p[2].Value } else { [long]$p[7].Value }
    $done = $e.TimeCreated.Ticks
    [pscustomobject]@{ op = $kind; flags = '{0:x}' -f $p[1].Value; at = $(if ($e.Id -eq 14) { 0L } else { [long]$p[4].Value }); len = $(if ($e.Id -eq 14) { 0L } else { [long]$p[2].Value })
        start = $done - [long]($took * 1e7 / $freq); done = $done; own = $e.TimeCreated -lt $between; who = '' }
})
"ASKED ${Letter}: $(($ops | Group-Object op, flags, own | ForEach-Object { "[op, flags, our own ten: $($_.Name)] $($_.Count)" }) -join '; ')"
if ($ops.Count -eq 0) {
    $all | Select-Object -First 5 | ForEach-Object { "SAMPLE $($_.ProviderName) $($_.Id): $(($_.Properties | ForEach-Object Value) -join ' | ')" }
    return
}
# Whose clusters each write went to.
$writes = @($ops | Where-Object { $_.op -eq 'write' -and $_.at -ge $part })
$owner = @{}
$clusters = @($writes | ForEach-Object { [long](($_.at - $part) / $cluster) } | Sort-Object -Unique)
for ($i = 0; $i -lt $clusters.Count; $i += 1000) {
    $some = $clusters[$i..([Math]::Min($i + 999, $clusters.Count - 1))]
    foreach ($l in fsutil volume querycluster "${Letter}:" @some) {
        if ($l -match '^Cluster (0x[0-9a-f]+) used by \S+ (.*)$') { $owner[[Convert]::ToInt64($Matches[1], 16)] = $Matches[2] }
    }
}
foreach ($w in $writes) { $w.who = "$($owner[[long](($w.at - $part) / $cluster)])" }
$kind = { if ($_.who -match '\$LogFile') { 'journal' } elseif ($_.who -match '\\\$') { 'other of NTFS' } elseif ($_.who) { 'files' } else { 'free now' } }
"ASKED ${Letter}: writes by owner and flags: $(($writes | Group-Object $kind, flags | ForEach-Object { "[$($_.Name)] $($_.Count)" }) -join '; ')"
$j = @($writes | Where-Object { $_.who -match '\$LogFile' } | Sort-Object start)
$fl = @($ops | Where-Object op -eq 'flush')
$open = 0
for ($k = 1; $k -lt $j.Count; $k++) {
    $before = $j[$k - 1]
    if ($before.at -eq $j[$k].at -or $before.done -gt $j[$k].start) { continue }
    if (-not ($fl | Where-Object { $_.start -ge $before.done -and $_.done -le $j[$k].start })) { $open++ }
}
"ASKED ${Letter}: journal writes $($j.Count), flushes of the disk $($fl.Count); a journal write sent after the one before it was answered, elsewhere, and with no flush between: $open"
$x = @($j + $fl | Sort-Object start | Select-Object -Last 60 | ForEach-Object { if ($_.op -eq 'flush') { 'F' } else { "W$(($_.at - $part) / 4096)+$($_.len / 4096)" } })
"ASKED ${Letter}: the last of them: $($x -join ' ')"
Remove-Item -Recurse -Force $dir
