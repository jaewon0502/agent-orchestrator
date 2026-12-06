# Mac measurement fixtures

All fixtures here are synthetic. The `*_warn.txt` and `ps_docker_idle.txt` files keep the
exact line layout of a real macOS recording (Apple Silicon, 16 KiB pages, pressure level
"warn") taken with the same commands `orch.measure.mac` runs, but every number, PID and
counter was replaced with made-up, round values so the files describe no real machine.
Real recordings stay in the git-ignored `records/` directory and are never committed.

| File | Kind | Source |
|---|---|---|
| `vm_stat_warn.txt` | synthetic, recorded layout | `/usr/bin/vm_stat` layout. 32 GiB of 16 KiB pages; wired and compressor pages chosen so compressor headroom is negative (the "warn" case) |
| `sysctl_warn.txt` | synthetic, recorded layout | `/usr/sbin/sysctl` with `mac.SYSCTL_KEYS`. `hw.memsize` matches the page counts of `vm_stat_warn.txt` |
| `ps_docker_idle.txt` | synthetic PIDs, recorded layout | `/bin/ps -A -o pid=,ppid=,uid=,comm=`. PIDs renumbered with parent links kept. Rows: system daemons, the Docker Desktop app with its VM stopped (Resource Saver), a few user processes. Most user apps were removed |
| `synthetic_ps_vms.txt` | synthetic | Same `ps` format. VM process names and paths are modeled on DESIGN.md §17.4 (detect a Mac VM with ps, never call docker) and the publicly documented binaries of Docker Desktop (`com.docker.virtualization`, `com.docker.krun`, `com.docker.hyperkit`), Virtualization.framework (`com.apple.Virtualization.VirtualMachine` XPC service), krunkit, vfkit, QEMU, OrbStack, Lima and colima. Not recorded: Docker was not woken to record it. Replace with a recording made while each VM runs (P0-CONFIRM in `mac.py`) |
| `synthetic_vm_stat_intel.txt` | synthetic | `vm_stat` layout of `vm_stat_warn.txt` with a 4096-byte page size (Intel Macs), round numbers for hand-checked byte math |
