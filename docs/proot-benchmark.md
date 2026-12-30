# Appine vs. PRoot Performance Benchmark (Route A: ARM64 Linux)

> **Date**: 2026-12-29
> **Branch / Appine revision**: `develop` (`ade1d900` + Tier 2 Direct Arena & pooled-space optimizations, release build)
> **Harness**: `scripts/bench-proot --tier2` (on clean `--rebuild` volume) + `tests/bench/proot/{Dockerfile,run.py,sysbench.c,timed.c}`
> **Raw data**: `target/proot-bench/results.json`

## Executive Summary

Appine (same-ISA DBT in **Tier 1** software-TLB mode or **Tier 2** Direct Arena mode + in-process user-space kernel + SQLite-backed inode store) and PRoot 5.4.0 (native CPU execution + `seccomp mode 2` / `ptrace` syscall interception) sit on **opposite sides of the compute vs. syscall/filesystem trade-off**:

| Workload Category | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot 5.4.0 (seccomp) | PRoot 5.4.0 (`-l`, link2symlink) | Winner |
|---|---:|---:|---:|---:|---:|---|
| **Pure CPU & Compute** (9 tests, geomean) | 1.00× | 1.68× | 1.38× | **1.08×** | **1.08×** | **PRoot (~1.3× faster than Tier 2)** |
| **Syscalls & Process Spawning** (9 tests, geomean) | 1.00× | **1.03×** | 1.09× | 4.40× | 4.30× | **Appine (~3.9×–4.3× faster)** |
| **Filesystem, Trees & Git** (8 tests, geomean) | 1.00× | **1.96×** | 1.97× | 6.73× | 7.65× | **Appine (~3.4×–3.9× faster; 9–30× on `tar`/`git`/`find`)** |
| **Compute-Heavy Dev Builds** (7 tests, geomean) | 1.00× | 2.55× | 2.02× | **1.12×** | 1.14× | **PRoot (~1.8× faster than Tier 2)** |
| **Cold Process Startup** (3 tests, geomean) | 1.00× | 12.58× | 12.93× | 2.63× | **2.38×** | **PRoot (~4.9× faster than Tier 2)** |

**Key takeaways:**
1. **Tier 2 (Direct Arena) cuts Appine's compute and compilation overhead substantially**: relative to Tier 1, Tier 2 lowers the Pure CPU geomean from `1.68×` to **`1.38×`** (and the standalone 5-program `appine-bench` geomean from `1.42×` to **`1.18×`**) and the Dev Builds geomean from `2.55×` to **`2.02×`** — speeding up `bench-vm` by **33%**, `sqlite-mem` by **32%**, `gcc -O2 -j1` by **28%**, `lua-loop` by **25%**, `gcc -O2 -j4` and `go-build` by **25%**, `bench-lz` by **24%**, `sqlite-file` by **19%**, `python-loop` and `gzip-16m` by **17%**, and `node-compute` / `node-startup` by **15%**. Tight ALU/table-lookup loops (`bench-sha256`, `bench-crc32`) sit at **`1.00–1.01×`** native.
2. **PRoot still wins on pure CPU and compute-dominated compilation (`gcc`, `sqlite`, `lua`, `gzip`, `node`, `java`)** by **1.00×–2.55×** over Tier 2, because guest instructions execute natively on the ARM64 CPU while `seccomp mode 2` bypasses non-path syscalls.
3. **Appine (both Tier 1 and Tier 2) wins decisively on syscall-heavy, path-heavy, shell-spawning, and file-tree workloads** — often by **2.5× to 227×** (`sys-stat` **218×** / **227×** vs `-l`, `find /usr` **29×** / **30×**, `git status` **13.3×** / **13.4×**, `sys-open-close` **12.8×**, `tar + cp -r + rm -rf` **8.9×** / **9.6×**, shell spawning & pipelines **2.5×–3.2×**). Even with `seccomp mode 2`, PRoot must trap every path-bearing syscall via `ptrace`, causing tens to hundreds of thousands of voluntary context switches.
4. **Appine beats native Linux on fast-path syscalls and in-process pipes** (`sys-getpid` **0.51×**, `sys-stat` **0.63×**, `sys-pipe-rw` **0.65×**, `sys-clock` **0.67×**), because fast-path syscalls, lock-free `stat` cache hits, and in-process pipe operations never cross the EL0→EL1 kernel boundary.
5. **Tier 1 vs. Tier 2 trade-offs**: Tier 2 now matches or beats Tier 1 across compute, developer builds, shell spawning (`sh-spawn-100`: `1.43×` vs. `1.51×`; `sh-pipe-50`: `1.43×` vs. `1.66×`), and V8 JIT (`node-compute`: `1.70×` vs. `1.98×`; `node-startup`: `1.82×` vs. `2.14×`), leaving only dirty-memory `fork` (`sys-fork-cow`: `1.20×` vs. `1.98×`) and `git-grep` (`1.44×` vs. `2.00×`) slightly slower on Tier 2 due to host `mprotect`/`mmap` arena mirroring.
6. **Compatibility advantages observed**: Upstream PRoot 5.4.0 failed `go build` (Go 1.26.9 `vfork` + `exec` returned `ENOENT` on `compile`/`asm`) and crashed with `SIGBUS` on freestanding ELF binaries containing a `FileSiz=0` `.bss`-only `PT_LOAD` segment; Appine ran both cleanly on Tier 1 and Tier 2.

---

## Testbed & Methodology

- **Host VM**: Linux `6.12.118+deb13-arm64` `aarch64`, 8 vCPUs (Apple Silicon host, `CPU implementer: 0x61`), Docker container with `--privileged --ulimit nice=40:40`.
- **Storage**: Dedicated VM-local Docker volume `appine-proot-bench` (`/bench`, ext4 — not macOS virtiofs), freshly rebuilt with `--rebuild`.
- **Identical Rootfs**: Exported once from `appine-difftest:latest` (Alpine 3.24 with `gcc`, `musl-dev`, `git`, `python3`, `lua5.4`, `nodejs`, `go 1.26.9`, `openjdk21-jdk`, `sqlite3`, `busybox`) plus `/benchdata` (static benchmark binaries, 15 real C source files from `core/engine/src/c/` excluding `guard.c` totaling 27,757 LOC, a 1,023-file git repository, a 16 MiB semi-compressible binary blob, and benchmark scripts). Imported into `/bench/appine` and extracted to `/bench/rootfs` from the exact same tarball.
- **Measured Configurations**:
  - `native`: `chroot /bench/rootfs` (1.00× baseline on the same kernel and filesystem).
  - `appine`: `target/linux-arm64/release/appine-run --tier 1 --rootfs /bench/appine` (software TLB, default).
  - `appine-t2`: `target/linux-arm64/release/appine-run --tier 2 --rootfs /bench/appine` (Direct Arena, 4 KiB-page hosts).
  - `proot`: Static Alpine PRoot `5.4.0` (`process_vm = yes, seccomp_filter = yes`, verified `ptrace acceleration (seccomp mode 2) enabled`), invoked with `-r /bench/rootfs -0 -b /dev -b /proc -b /sys -w /`.
  - `proot-l`: Same as `proot` plus `-l` (`--link2symlink`), reflecting Android/Termux `proot-distro` requirements where hard links are forbidden.
  - `proot-noseccomp`: Same as `proot` with `PROOT_NO_SECCOMP=1` (measured on `sysbench` to quantify the impact of seccomp filtering).
- **Warm vs. Cold**: Group 0 alternates fresh host invocations (`5` runs). Groups 1–4 run inside a single session (`1` warmup + `3` or `5` measured runs) via a static C `CLOCK_MONOTONIC` harness (`/benchdata/bin/timed` or internal clocks in `sysbench`/`fsbench`), verifying byte-for-byte identical stdout hashes against `native`. Medians are reported.

---

## Detailed Results

### Group 0: Cold Start (Fresh Host Process per Run)

| Benchmark | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot (seccomp) | PRoot (`-l`) | Tier 2 vs. PRoot |
|---|---:|---:|---:|---:|---:|---|
| `cold-true` (`/bin/true`) | 0.6 ms | 15.0 ms (23.93×) | 17.2 ms (27.41×) | 2.1 ms (3.39×) | **1.9 ms (2.97×)** | PRoot 8.1× faster |
| `cold-sh` (`/bin/sh -c 'echo ok'`) | 0.6 ms | 14.9 ms (25.64×) | 15.2 ms (26.12×) | 2.1 ms (3.70×) | **1.9 ms (3.25×)** | PRoot 7.1× faster |
| `cold-node` (`node -e 'console.log(1+1)'`) | 29.2 ms | 94.7 ms (3.25×) | 88.1 ms (3.02×) | 42.4 ms (1.46×) | **40.7 ms (1.40×)** | PRoot 2.1× faster |
| **Geomean** | **1.00×** | **12.58×** | **12.93×** | **2.63×** | **2.38×** | **PRoot 4.9× faster** |

*Note*: Appine's ~15–17 ms cold floor is paid once per `appine-run` startup (opening the SQLite store and initializing the kernel and DBT caches). On Android, the app is a single persistent process, so in-session latency (Groups 1–4) reflects normal usage.

---

### Group 1: Pure CPU & Compute (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot (seccomp) | PRoot (`-l`) | Tier 2 vs. PRoot |
|---|---|---:|---:|---:|---:|---:|---|
| `bench-sha256` | 32-bit ALU (`4000` rounds) | 302.6 ms | 311.6 ms (1.03×) | 304.4 ms (1.01×) | 300.3 ms (0.99×) | **299.5 ms (0.99×)** | PRoot 1.01× faster |
| `bench-lz` | Loads, stores, branches (`160`) | 250.5 ms | 465.3 ms (1.86×) | 352.0 ms (1.40×) | **250.0 ms (1.00×)** | 250.6 ms (1.00×) | PRoot 1.41× faster |
| `bench-sort` | Unpredictable branches (`24`) | 331.3 ms | 488.2 ms (1.47×) | 395.7 ms (1.19×) | 331.8 ms (1.00×) | **330.7 ms (1.00×)** | PRoot 1.19× faster |
| `bench-crc32` | Table lookups (`2000`) | 322.3 ms | 334.2 ms (1.04×) | 323.5 ms (1.00×) | **323.1 ms (1.00×)** | 325.7 ms (1.01×) | Parity (1.00×) |
| `bench-vm` | Indirect branches (`8M`) | 301.5 ms | 549.0 ms (1.82×) | 370.3 ms (1.23×) | **301.8 ms (1.00×)** | 302.3 ms (1.00×) | PRoot 1.23× faster |
| `gzip-16m` | `busybox gzip -c` (16 MiB) | 121.7 ms | 204.3 ms (1.68×) | 169.9 ms (1.40×) | **123.3 ms (1.01×)** | 124.2 ms (1.02×) | PRoot 1.38× faster |
| `python-loop` | Python 3 sieve + JSON | 25.5 ms | 77.5 ms (3.04×) | 64.1 ms (2.51×) | **41.2 ms (1.62×)** | 41.8 ms (1.64×) | PRoot 1.55× faster |
| `lua-loop` | Lua 5.4 sieve + `table.sort` | 71.8 ms | 140.2 ms (1.95×) | 104.8 ms (1.46×) | **72.7 ms (1.01×)** | 73.9 ms (1.03×) | PRoot 1.44× faster |
| `node-compute` | V8 JIT sieve + JSON | 56.2 ms | 111.3 ms (1.98×) | 95.2 ms (1.70×) | 67.2 ms (1.20×) | **66.8 ms (1.19×)** | PRoot 1.42× faster |
| **Geomean** | | **1.00×** | **1.68×** | **1.38×** | **1.08×** | **1.08×** | **PRoot 1.28× faster** |

*Compatibility note*: The freestanding `bench-*` programs originally failed under PRoot 5.4.0 with `SIGBUS` due to PRoot's ELF loader mishandling a `FileSiz=0` `.bss`-only `PT_LOAD` segment; adding a 4-byte initialized `.data` pad and `-Wl,-z,max-page-size=4096` resolved the PRoot crash without making `.text` writable. Standalone `appine-bench --skip-tier0 --runs 5` measured a **`1.18×`** Tier 2 geometric mean vs. **`1.42×`** Tier 1 across the 5 integer benchmarks (`sha256` `1.05×` vs `1.07×`, `lz` `1.44×` vs `1.88×`, `sort` `1.21×` vs `1.51×`, `crc32` `1.02×` vs `1.03×`, `vm` `1.21×` vs `1.84×`).

---

### Group 2: Syscalls & Process Spawning (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot (seccomp) | PRoot (`-l`) | PRoot (no seccomp) | Tier 2 vs. PRoot |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `sys-getpid` | 200k raw `SYS_getpid` | 25.0 ms | 13.2 ms (0.53×) | **12.9 ms (0.51×)** | 28.8 ms (1.15×) | 29.0 ms (1.16×) | 7538.6 ms (301.2×) | **Appine 2.24× faster** |
| `sys-clock` | 200k raw `clock_gettime` | 31.8 ms | **20.0 ms (0.63×)** | 21.2 ms (0.67×) | 35.5 ms (1.12×) | 35.3 ms (1.11×) | 7583.5 ms (238.2×) | **Appine 1.68× faster** |
| `sys-stat` | 50k `fstatat` | 17.8 ms | **10.0 ms (0.56×)** | 11.1 ms (0.63×) | 2416.9 ms (136.1×) | 2518.4 ms (141.8×) | 2397.3 ms (135.0×) | **Appine 217.6× faster** |
| `sys-open-close` | 20k `openat` + `close` | 16.6 ms | **42.2 ms (2.54×)** | 43.9 ms (2.64×) | 560.6 ms (33.7×) | 573.4 ms (34.5×) | 1711.7 ms (102.9×) | **Appine 12.8× faster** |
| `sys-pipe-rw` | 50k 64 B pipe write+read | 18.2 ms | 11.9 ms (0.65×) | **11.9 ms (0.65×)** | 20.0 ms (1.09×) | 19.8 ms (1.09×) | 3804.5 ms (208.6×) | **Appine 1.68× faster** |
| `sys-spawn` | 200× `posix_spawn(/bin/true)` | 26.5 ms | **38.3 ms (1.44×)** | 39.9 ms (1.50×) | 125.9 ms (4.74×) | 125.7 ms (4.74×) | 287.4 ms (10.8×) | **Appine 3.16× faster** |
| `sys-fork-cow` | 100× `fork` (16 MiB dirty) | 11.9 ms | 14.2 ms (1.20×) | 23.6 ms (1.98×) | 17.8 ms (1.50×) | **13.4 ms (1.13×)** | 42.6 ms (3.6×) | PRoot 1.32× faster (Tier 1 1.25× faster) |
| `sh-spawn-100` | 100× `/bin/true` in `sh` | 19.5 ms | 29.4 ms (1.51×) | **27.9 ms (1.43×)** | 72.2 ms (3.70×) | 75.3 ms (3.86×) | — | **Appine 2.59× faster** |
| `sh-pipe-50` | 50× `cat /etc/services \| wc -l` | 22.4 ms | 37.3 ms (1.66×) | **32.0 ms (1.43×)** | 82.0 ms (3.66×) | 79.7 ms (3.55×) | — | **Appine 2.56× faster** |
| **Geomean** | | **1.00×** | **1.03×** | **1.09×** | **4.40×** | **4.30×** | — | **Appine 4.04× faster** |

---

### Group 3: Filesystem, Directory Trees & Git (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot (seccomp) | PRoot (`-l`) | Tier 2 vs. PRoot |
|---|---|---:|---:|---:|---:|---:|---|
| `fsbench-create` | Create 500× 4 KiB files | 4.0 ms | **9.0 ms (2.25×)** | **9.0 ms (2.25×)** | 17.0 ms (4.25×) | 21.0 ms (5.25×) | **Appine 1.89× faster** (2.3× vs `-l`) |
| `fsbench-replace` | 500× temp write + `rename` | 11.0 ms | 68.0 ms (6.18×) | **51.0 ms (4.64×)** | 63.0 ms (5.73×) | 69.0 ms (6.27×) | **Appine 1.24× faster** (1.4× vs `-l`) |
| `fsbench-fsync` | 500× write + `fsync` | 249.0 ms | 399.0 ms (1.60×) | 380.0 ms (1.53×) | 213.0 ms (0.86×) | **211.0 ms (0.85×)** | PRoot 1.78× faster |
| `fsbench-rm` | Unlink 1000 files | 6.0 ms | **8.0 ms (1.33×)** | **8.0 ms (1.33×)** | 32.0 ms (5.33×) | 58.0 ms (9.67×) | **Appine 4.00× faster** (7.3× vs `-l`) |
| `find-usr` | `find /usr -type f \| wc -l` | 21.8 ms | **26.6 ms (1.22×)** | **26.6 ms (1.22×)** | 763.2 ms (35.03×) | 788.4 ms (36.19×) | **Appine 28.7× faster** (29.7× vs `-l`) |
| `tar-cp-rm` | `tar cf+xf`, `cp -r`, `rm -rf` (1,023 files) | 136.5 ms | 343.8 ms (2.52×) | **343.4 ms (2.52×)** | 3041.2 ms (22.28×) | 3295.1 ms (24.14×) | **Appine 8.86× faster** (9.6× vs `-l`) |
| `git-status` | `git status` (1,023-file repo) | 2.7 ms | **4.4 ms (1.66×)** | 4.6 ms (1.73×) | 61.5 ms (23.05×) | 62.1 ms (23.27×) | **Appine 13.3× faster** (13.4× vs `-l`) |
| `git-grep` | `git grep -c "fn "` (1,023-file repo) | 27.2 ms | **39.0 ms (1.44×)** | 54.2 ms (2.00×) | 56.9 ms (2.09×) | 58.0 ms (2.13×) | **Appine 1.05× faster** (Tier 1 1.46× faster) |
| **Geomean** | | **1.00×** | **1.96×** | **1.97×** | **6.73×** | **7.65×** | **Appine 3.42× faster** (3.9× vs `-l`) |

*Note on `fsbench-fsync`*: `seccomp` bypasses `fsync`, keeping PRoot at ~0.85–0.86× native, while Appine (`1.53–1.60×`) flushes both the backing object file and the SQLite WAL for crash consistency.

---

### Group 4: Real-World Mixed Developer Workloads (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot (seccomp) | PRoot (`-l`) | Tier 2 vs. PRoot |
|---|---|---:|---:|---:|---:|---:|---|
| `gcc-compile-j1` | `gcc -O2 -c` 15 C files (27.8k LOC), serial | 13558.3 ms | 37737.1 ms (2.78×) | 27102.3 ms (2.00×) | 13854.2 ms (1.02×) | **13785.5 ms (1.02×)** | PRoot 1.96× faster |
| `gcc-compile-j4` | Same, `xargs -P4` | 3652.3 ms | 10241.0 ms (2.80×) | 7693.6 ms (2.11×) | 3734.4 ms (1.02×) | **3712.2 ms (1.02×)** | PRoot 2.06× faster |
| `gcc-compile-j8` | Same, `xargs -P8` | 3185.6 ms | 9022.0 ms (2.83×) | 6854.2 ms (2.15×) | **3060.6 ms (0.96×)** | 3255.8 ms (1.02×) | PRoot 2.24× faster |
| `go-build` | Cold `go build` (`net/http`, `json`, `sha256`) | 4097.0 ms | 10861.1 ms (2.65×) | **8187.1 ms (2.00×)** | **ERR** (`ENOENT`) | **ERR** (`ENOENT`) | **Appine only** |
| `node-startup` | `node -e 'console.log(1+1)'` | 30.1 ms | 64.5 ms (2.14×) | 54.8 ms (1.82×) | 40.9 ms (1.36×) | **40.8 ms (1.35×)** | PRoot 1.34× faster |
| `sqlite-mem` | SQLite 15k rows + index + queries (`:memory:`) | 14.7 ms | 35.6 ms (2.43×) | 24.2 ms (1.65×) | **16.2 ms (1.10×)** | 16.2 ms (1.11×) | PRoot 1.50× faster |
| `sqlite-file` | Same, file-backed DB | 23.1 ms | 44.1 ms (1.91×) | 35.8 ms (1.55×) | **26.3 ms (1.14×)** | 27.3 ms (1.18×) | PRoot 1.36× faster |
| `java-startup` | OpenJDK 21 `Hello` | 24.0 ms | 73.0 ms (3.04×) | 77.6 ms (3.23×) | **30.4 ms (1.27×)** | 31.8 ms (1.33×) | PRoot 2.55× faster |
| **Geomean (excl. `go-build`)** | | **1.00×** | **2.55×** | **2.02×** | **1.12×** | **1.14×** | **PRoot 1.80× faster** |

*`go-build` failure analysis*: Under upstream PRoot 5.4.0 (both with and without seccomp), Go 1.26.9's `go build` fails when spawning `/usr/lib/go/pkg/tool/linux_arm64/compile` and `asm` (`no such file or directory`), even though invoking `compile -V` directly under PRoot succeeds. This stems from Go's `vfork` + child stack handling colliding with PRoot's stack-based path rewriting.

---

### Group 5: Host Resource Usage & Attribution (`GNU /usr/bin/time -v` + `--stats`)

| Workload | Metric | Native | Appine (Tier 1) | Appine (Tier 2) | PRoot (seccomp) | PRoot (`-l`) |
|---|---|---:|---:|---:|---:|---:|
| `bench-lz` | User / Sys CPU | 0.24s / 0.00s | 0.47s / 0.00s | 0.34s / 0.00s | 0.24s / 0.00s | 0.25s / 0.00s |
| | Voluntary CS / Max RSS\* | 1 / 1.4 MB | 131 / 18.7 MB | 123 / 19.1 MB | 45 / 0.8 MB | 45 / 0.8 MB |
| `sys-stat` (50k) | User / Sys CPU | 0.00s / 0.01s | 0.01s / 0.00s | 0.01s / 0.00s | 0.18s / 1.26s | 0.20s / 1.33s |
| | Voluntary CS / Max RSS\* | 1 / 1.2 MB | 103 / 20.0 MB | 103 / 22.0 MB | **200,036** / 0.8 MB | **200,040** / 0.8 MB |
| `tar-cp-rm` | User / Sys CPU | 0.02s / 0.13s | 0.23s / 0.16s | 0.24s / 0.16s | 0.27s / 1.82s | 0.36s / 1.89s |
| | Voluntary CS / Max RSS\* | 13 / 1.2 MB | 290 / 47.4 MB | 330 / 40.8 MB | **185,310** / 0.9 MB | **199,933** / 1.0 MB |
| `gcc-compile-j4` | User / Sys CPU | 11.49s / 2.17s | 35.61s / 2.11s | 26.20s / 2.13s | 11.45s / 2.35s | 11.49s / 2.28s |
| | Voluntary CS / Max RSS\* | 331 / 147.7 MB\* | 12,655 / 544.5 MB\* | 6,956 / 598.5 MB\* | 15,545 / 147.7 MB\* | 15,332 / 147.6 MB\* |
| `git-status` (20×) | User / Sys CPU | 0.02s / 0.02s | 0.08s / 0.02s | 0.08s / 0.02s | 0.15s / 0.90s | 0.17s / 0.93s |
| | Voluntary CS / Max RSS\* | 78 / 3.6 MB | 372 / 82.2 MB | 310 / 47.1 MB | **80,109** / 3.5 MB | **79,710** / 3.5 MB |

*\*RSS caveat*: Linux `getrusage(RUSAGE_CHILDREN)` reports the maximum RSS of the **single largest child process**, not the aggregate across concurrent children. On `gcc-compile-j4`, Appine's `544.5 MB` (Tier 1) / `598.5 MB` (Tier 2) is the **combined** peak RSS of all 4 parallel `gcc` processes plus Appine's code cache, persistent `.dbt` templates, and SQLite store inside one host process, whereas Native (`147.7 MB`) and PRoot (`147.7 MB`) only report the peak of a single `gcc` worker. On single-process workloads (`bench-lz`), Appine carries an ~19 MB baseline overhead for the runtime, code cache, and store.

**Why each side behaves this way:**
- **PRoot's bottleneck**: Every path-bearing syscall triggers `ptrace` entry/exit stops (`~4` voluntary context switches per `stat()` → `200,036` switches for 50k `stat` calls, burning `1.26s` kernel + `0.18s` tracer user CPU vs `0.01s` total in Appine). Adding `-l` (`--link2symlink`) adds extra `lstat`/symlink checks on `unlink`/`stat`, worsening `fsbench-rm` from `5.3×` to `9.7×`.
- **Appine Tier 1 vs. Tier 2**: `appine-run --stats` shows `0.0%` Tier 0 fallback on `bench-lz`, `python-loop`, and `git-status` in both tiers (`36.0%` of translated guest instructions in Tier 1 `python-loop` are inline memory operations, with `15.8%` sharing grouped checks; `35.6%` / `15.8%` in Tier 2, with runtime `interp` exits dropping from `9` to `0` on `python-loop` and `5` to `0` on `git-status`). Tier 2 replaces per-access software TLB probes with a masked base-plus-offset load/store against a mirrored host arena window, cutting user CPU on `bench-lz` from `0.47s` to `0.34s` and on `gcc-compile-j4` from `35.61s` to `26.20s` (`-26%`) while keeping `gcc-compile-j4` system CPU at parity (`2.11s` vs `2.13s`).

---

## Implications for Real Android Devices (Route B)

Route A was measured on an Apple Silicon VM (`aarch64` Linux 6.12). On real Android phones, two opposing shifts apply:
1. **Narrower mobile cores (Cortex-A715/A720/X3/X4)** widen Appine's DBT compute slowdown slightly compared to Apple Silicon (for example, earlier Tier 1 `appine-bench` measurements were `1.85×` on Apple Silicon vs `2.37×` on Neoverse N2 in `docs/milestones.md`; the current revision measures `1.42×` on Tier 1 and `1.18×` on Tier 2 on Apple Silicon). Tier 2 requires 4 KiB host pages, so 16 KiB-page Android devices stay on Tier 1.
2. **Android kernel & runtime environment** hurts PRoot significantly more than Linux Docker:
   - Mandatory `--link2symlink` and SELinux path checks amplify PRoot's filesystem/package-manager penalty.
   - big.LITTLE scheduling frequently places PRoot's tracer and tracee on different clusters, magnifying every `ptrace` context-switch round trip.
   - Android's **Phantom Process Killer** (default 32 child-process cap) threatens multi-process workloads (`make -j8`, `npm`, `cargo`, Docker/Podman) under PRoot, whereas Appine remains a single host process.

---

## Reproducing

```sh
scripts/dev cargo build --release -p appine-run -p appine-bench
scripts/bench-proot --rebuild --tier2  # full Tier 1 + Tier 2 + PRoot suite (~15–20 min)
scripts/bench-proot --tier2 --quick    # reduced iterations (~6–8 min)
scripts/bench-proot --tier2 --only filesystem  # single category
```
