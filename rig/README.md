# store-io power-cut rig

Cuts a drive's power while store-io writes to it, and says afterwards whether anything store-io acknowledged is missing. A standalone workspace, never published.

**No drive has been tested with it yet.** So far it has run against simulated drives only (`cargo test --release`), where it must pass an honest one and catch each of these: a receipt given without its flush, a receipt given before its change, a drive that ignores flushes, and an older copy of the store shown as the current one.

## Two machines

- `rig-agent` runs on the machine whose drive loses its power, started at every boot. It makes changes to a store and tells the controller of each one before it makes it, and again once store-io gave its receipt.
- `rig-control` runs on a machine that keeps its power. It orders the changes, works the switch, keeps the log and judges.

```text
rig-control run --dir campaign --listen 0.0.0.0:7000 --switch ./switch
rig-agent --root /mnt/drive/site --to controller:7000 --counters ./counters
```

`/mnt/drive/site` is a directory made on the drive, not the place it is mounted at: until it is there the drive is not, and the agent waits. `switch cut` cuts the power of the drive and prints two numbers: the microseconds until every supply rail was dead, and the millivolts then left on the higher one. `switch on` turns it back on and starts the machine anew, whose memory may hold what the drive lost. `counters` prints the drive's own count of its power cycles and of its unsafe shutdowns.

The campaign stops, and says why, rather than guess: if the machine did not start anew after a cut (a machine that kept running shows what its memory holds, not what the drive kept), if the drive is not there, if the switch failed, if the agent goes on after a cut, or if the drive, its firmware, the system or the agent's program is not the one it began with. Run it again once that is put right. No count carries over to another drive or another build.

## What is judged

After each cut the store is first opened read-only and everything in it is read, then opened for writing and read again. Every byte acknowledged must be there. A change under way may be there, not there, or, for a write into a region, there in part; a file, a slot's object and a region's size are the old or the new, whole. Nothing else may have changed, and nothing replaced may come back. What was found becomes what must stay.

A cut counts only if both rails died in time, the machine started anew, the drive counted one more power cycle and one more unsafe shutdown, and, before the rails began to fall, a receipt had just been given and a change was under way. The others are void: they are judged too, and a loss in one ends the campaign like any other.

The changes come in nine scenes, drawn by the campaign's seed: bursts, flush storms, new regions, growth, release and recycle, slot commits, files, copy and swap, and idling before work. Which kinds of change were under way is counted too, and each kind needs its own number of cuts.

## The files

A campaign's directory holds its settings, the log of each session, what was found after each cut and a line for each cut. `rig-control judge <dir>` comes to the verdict again from these files alone, and says so if they disagree with it. A campaign that was stopped goes on when `run` is given the same directory and settings. A loss stays: nothing is written after it, and running again only says it again.

To see that a campaign on a drive would catch a loss, run others there with `--flaw no-flush`, `no-write`, `old-copy` and `old-open`. Each must end in a loss, but for `no-flush` on a drive that keeps its cache.

A clean count proves a bound, not perfection: with no loss in 3,000 cuts, at most 0.1% of cuts lose data, at 95% confidence, for cuts like these on this drive.
