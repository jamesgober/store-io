# What Windows asks of a disk while a workload of tests/crash.rs runs in a new
# directory of its volume: every command its port driver completed.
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
logman create trace asked -ets -o $etl -p Microsoft-Windows-StorPort 0xffffffffffffffff 0xff -nb 256 512 -bs 1024 | Out-Host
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

$all = Get-WinEvent -Path $etl -Oldest -ErrorAction SilentlyContinue
"ASKED ${Letter}: events: $(($all | Group-Object Id | Sort-Object Count -Descending | Select-Object -First 12 | ForEach-Object { "$($_.Name)x$($_.Count)" }) -join ', ')"
$ops = @(foreach ($e in $all) {
    if ($e.Id -notin 222, 223) { continue }
    $p = $e.Properties
    if ($p[0].Value -ne $d.SCSIPort -or $p[1].Value -ne $d.SCSIBus -or $p[2].Value -ne $d.SCSITargetId -or $p[3].Value -ne $d.SCSILogicalUnit) { continue }
    $c = [byte[]]$p[6].Value
    $done = $e.TimeCreated.Ticks
    $o = [pscustomobject]@{ op = $c[0]; fua = $false; at = 0L; len = 0L; start = $done - [long]$p[4].Value; done = $done; own = $e.TimeCreated -lt $between; who = '' }
    switch ($c[0]) {
        0x2A { $o.fua = [bool]($c[1] -band 8); $o.at = ([long]$c[2] -shl 24) + ([long]$c[3] -shl 16) + ([long]$c[4] -shl 8) + $c[5]; $o.len = ([long]$c[7] -shl 8) + $c[8] }
        0x8A { $o.fua = [bool]($c[1] -band 8); foreach ($i in 2..9) { $o.at = ($o.at -shl 8) + $c[$i] }; foreach ($i in 10..13) { $o.len = ($o.len -shl 8) + $c[$i] } }
    }
    $o
})
"ASKED ${Letter}: commands: $(($ops | Group-Object op, fua, own | ForEach-Object { "[op, write-through, our own ten: $($_.Name)] $($_.Count)" }) -join '; ')"
if ($ops.Count -eq 0) {
    $all | Select-Object -First 5 | ForEach-Object { "SAMPLE $($_.Id): $(($_.Properties | ForEach-Object Value) -join ' | ')" }
    $all | Where-Object Id -in 222, 223 | Select-Object -First 5 | ForEach-Object { "SAMPLE $($_.Id): $(($_.Properties | ForEach-Object Value) -join ' | ')" }
    return
}
# Whose clusters each write went to.
$writes = @($ops | Where-Object { $_.op -in 0x2A, 0x8A -and $_.at * $sector -ge $part })
$owner = @{}
$clusters = @($writes | ForEach-Object { [long](($_.at * $sector - $part) / $cluster) } | Sort-Object -Unique)
for ($i = 0; $i -lt $clusters.Count; $i += 1000) {
    $some = $clusters[$i..([Math]::Min($i + 999, $clusters.Count - 1))]
    foreach ($l in fsutil volume querycluster "${Letter}:" @some) {
        if ($l -match '^Cluster (0x[0-9a-f]+) used by \S+ (.*)$') { $owner[[Convert]::ToInt64($Matches[1], 16)] = $Matches[2] }
    }
}
foreach ($w in $writes) { $w.who = "$($owner[[long](($w.at * $sector - $part) / $cluster)])" }
$kind = { if ($_.who -match '\$LogFile') { 'journal' } elseif ($_.who -match '\\\$') { 'other of NTFS' } elseif ($_.who) { 'files' } else { 'free now' } }
"ASKED ${Letter}: writes by owner, write-through: $(($writes | Group-Object $kind, { $_.fua } | ForEach-Object { "[$($_.Name)] $($_.Count)" }) -join '; ')"
$j = @($writes | Where-Object { $_.who -match '\$LogFile' } | Sort-Object start)
$fl = @($ops | Where-Object op -in 0x35, 0x91)
$open = 0
for ($k = 1; $k -lt $j.Count; $k++) {
    $before = $j[$k - 1]
    if ($before.at -eq $j[$k].at -or $before.done -gt $j[$k].start) { continue }
    if (-not ($fl | Where-Object { $_.start -ge $before.done -and $_.done -le $j[$k].start })) { $open++ }
}
"ASKED ${Letter}: journal writes $($j.Count), flushes of the disk $($fl.Count); a journal write sent after the one before it was answered, elsewhere, and with no flush between: $open"
$x = @($j + $fl | Sort-Object start | Select-Object -Last 60 | ForEach-Object { if ($_.op -in 0x35, 0x91) { 'F' } else { "W$($_.at)+$($_.len)$(if ($_.fua) { '!' })" } })
"ASKED ${Letter}: the last of them: $($x -join ' ')"
Remove-Item -Recurse -Force $dir
