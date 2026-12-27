# store-io power-cut rig

Cuts a drive's power while store-io writes to it, and says afterwards whether anything store-io acknowledged is missing. A standalone workspace, never published.

**No drive has been tested with it yet.** So far it has run against simulated drives only (`cargo test --release`), where it must pass an honest one and catch each of these: a receipt given without its flush, a receipt given before its write, a drive that ignores flushes, and an older copy of the store shown as the current one.

## Two machines

- `rig-agent` runs on the machine whose drive loses its power, started at every boot. It makes changes to a store and tells the controller of each one before it makes it, and again once store-io gave its receipt.
- `rig-control` runs on a machine that keeps its power. It orders the changes, works the switch, keeps the log and judges.

```text
rig-control run --dir campaign --listen 0.0.0.0:7000 --switch ./switch
rig-agent --root /mnt/drive --to controller:7000 --counters ./counters
```

`switch cut` cuts the power and prints two numbers: the microseconds until every supply rail was dead, and the millivolts then left on the higher one. `switch on` turns the power back on. `counters` prints the drive's own count of its power cycles and of its unsafe shutdowns.

## What is judged

After each cut the store is first opened read-only and everything in it is read, then opened for writing and read again. Every byte acknowledged must be there. A change under way may be there, not there, or, for a write into a region, there in part; a file, a slot's object and a region's size are the old or the new, whole. Nothing else may have changed, and nothing replaced may come back. What was found becomes what must stay.

A cut counts only if both rails died in time, the drive counted one more power cycle and one more unsafe shutdown, a receipt was given just before, and a change was under way. The others are void: they are judged too, and a loss in one ends the campaign like any other.

The changes come in nine scenes, drawn by the campaign's seed: bursts, flush storms, new regions, growth, release and recycle, slot commits, files, copy and swap, and idling before work.

## The files

A campaign's directory holds its settings, the log of each session, what was found after each cut and a line for each cut. `rig-control judge <dir>` comes to the verdict again from these files alone, and says so if they disagree with it. A campaign that was stopped goes on when `run` is given the same directory and settings.

A clean count proves a bound, not perfection: with no loss in 3,000 cuts, at most 0.1% of cuts lose data, at 95% confidence, for cuts like these on this drive.
