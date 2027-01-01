# Control and cancellation follow-up to project issue 510

Local Linux review of dev/layerfs at
12ca71871764f2e178abe60639131d95802c817b901f2e0f2fdc0d0a7702fa21b4
against 3231442bdf4b28d538076f2e74c6d3c99fafc8e3934d9d6f16e59d150a291403d7.
The independently reviewed tree 12f79aa48a728890180fc14f9184fca6a1b542264d1843b71d8636cbef3554de65
differs only by the two slim evidence files in ../layerfs-project-510-copy.
The current record and its raw data were added after measurement.

## What changed

- Store method and access are classified together. The CLI shares host read
  routing and argument assembly. Workers still validate each envelope.
  The file family passes owned arguments through the route. At 100 MiB
  the caller makes three measured full payload copies instead of four.
  See ../layerfs-project-510-copy/slim.md for the isolated change.
- Per remote upgrade or compaction, one admitted sender both observes
  and sends cancellation. Two coordination threads become one. The
  shared begun and done atomics become one local boolean and disconnect
  on the existing channel. Both phases and final cancellation on unwind
  are signalled. The registered worker's Events uses the existing stop
  flag, avoiding a separate unused flag allocation.
- Per cancellable guest verification, two channels become one. The
  first message means the complete request went out. Disconnection
  releases either wait. The 900 ms safeguard remains.
- The PostgreSQL diagnostic relay still owns one channel and runs one
  thread. Disconnect replaces an optional sender guard and an explicit
  completion message. The caller's flag is borrowed. Snapshot readers
  still require an owned flag and sent wire cancels still prevent reuse.
- Production LOC from tools/production_loc.py --detail fell from 300156
  to 300021. Control fell by 124 (machine 30, Store 94), engine by 11
  (persistence). The intermediate PostgreSQL commit estimated 12.
  The measured delta supersedes that estimate. Core and API unchanged.

## Review and checks

Independent supplemental P1 review found no blocking issues. It covered
dispatch order, duplicate fields, leases, login revisions, credential
wiping, delayed scheduling, unwind and reuse of a stop flag. No upstream
sign-off. The reviewer ran the complete machine worker, Store route and
feature-enabled API worker fault programs 20 times each. The first fault
run lacked a Sandbox caller and two cases refused. Setting the caller
fixed the harness. The integrated run passed formatting, workspace Clippy,
412 tests across 16 programs (two ignored), and 24 API table tests.
The changed cancellation cases each passed 100 repetitions with four
concurrent copies on their respective branches. The PostgreSQL branch
passed 20 live program runs on a simple local server. The combined build
passed 12 live host-worker PostgreSQL tests with SCRAM and 46 PostgreSQL
diagnostic tests including a physical standby, missing extension, password
and TLS refusal cases. Linux only. No full workspace test run, remote
PostgreSQL, macOS or general concurrency qualification in this pass.

## Paired release measurements

Use the two source commits above, separate release target directories
and the Linux Docker setup in README.md. Rust 1.85.1, SQLite, 48 logical
CPUs, shared machine. Each sample starts a fresh home. The harness checks
response parity within each run and every write export against its input.
A and B are the release CLI paths, X and Y the source IDs. For each case
in small medium large read1 read4, keep the JSON printed by both commands.

    python3 -B calls.py "$A" "$A" "$X" "$X" "$case"
    python3 -B calls.py "$A" "$B" "$X" "$Y" "$case"

Each cell gives medians and percent change / maximum absolute baseline
pair spread. CPU combines caller and worker. Time is per completion.
Caller peak from wait4 includes a launcher floor on small cases.
See slim-results.json for raw values and executable hashes.

| Case | CPU ms | Elapsed ms | Caller peak MiB | Worker peak MiB |
| --- | --- | --- | --- | --- |
| small | 12.32 to 13.70 (+11.2% / 57.7%) | 22.86 to 31.23 (+36.6% / 77.0%) | 18.00 to 18.00 (+0.0% / 0.0%) | 28.12 to 28.88 (+2.7% / 4.1%) |
| medium | 22.97 to 21.27 (-7.4% / 2.1%) | 35.07 to 39.22 (+11.8% / 39.3%) | 19.21 to 19.21 (+0.0% / 0.0%) | 34.47 to 34.12 (-1.0% / 9.2%) |
| large | 1797.00 to 1684.20 (-6.3% / 10.2%) | 1353.42 to 1212.71 (-10.4% / 12.3%) | 409.88 to 310.09 (-24.3% / 0.2%) | 153.37 to 154.57 (+0.8% / 1.2%) |
| read1 | 4.55 to 4.05 (-11.0% / 30.8%) | 5.76 to 5.09 (-11.6% / 58.5%) | 16.88 to 16.88 (+0.0% / 0.0%) | 19.50 to 19.50 (+0.0% / 3.8%) |
| read4 | 3.91 to 6.16 (+57.8% / 22.9%) | 1.33 to 2.49 (+86.7% / 20.5%) | 17.62 to 17.62 (+0.0% / 0.0%) | 19.50 to 19.50 (+0.0% / 1.9%) |

The 40-read four-caller case exceeded noise in two pairs. To reduce
sensitivity to short load spikes we ran 400 reads per sample with both
build orders. Run the following with A,A then A,B then B,A, passing
source IDs in the corresponding order. The raw BA columns are B,A.

    sed 's/"read4": 40,/"read4": 400,/' calls.py | python3 -B - "$A" "$B" "$X" "$Y" read4

Across six longer comparison pairs, normalized to A,B, median CPU was
4.17 to 3.93 ms (-5.6%, AA spread 14.3%) and elapsed 1.39 to 1.32 ms
(-5.5%, spread 20.4%). The short regression did not reproduce. No
general speedup claim. The clearest gain is the 99.79 MiB decrease
in caller peak on the 100 MiB write. Worker peak changed within noise.
