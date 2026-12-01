# Rust Ferrobase vs Go PocketBase benchmark

Identical HTTP workloads, keep-alive, separate fresh data dirs, loopback only. The harness alternates which server runs first cell-by-cell and repeats every measurement for 3 rounds.

> **Historical snapshot (pre-W5).** The DELETE rows below predate the W5/W5b
> fixes and are retained for methodology and reproducibility. The current
> 3-round paired DELETE ratios are **1.48× / 1.64× / 1.70×** at c=1/8/32; see
> [`README.md`](README.md#delete-status). The other workload rows are unchanged.

- Generated: 2026-12-01T11:35:45.978Z (Asia/Shanghai)
- Command: `/Users/zhangjingshi/n/bin/node /Users/zhangjingshi/Documents/projects/ferrobase/tools/bench/compare.mjs --rounds 3 --concurrency 1,8,32 --out docs/bench/compare` (npm: `npm run bench:compare -- --rounds 3 --concurrency 1,8,32 --out docs/bench/compare`)
- Working directory: `/Users/zhangjingshi/Documents/projects/ferrobase`
- Harness commit: `4603eee5eb8ce1b8e7aadc791d9036408c968b91` on `master` (`4603eee`) — working tree dirty at measurement (results not yet committed)
- Host: ProductName:		macOS; ProductVersion:		26.4; BuildVersion:		25E246 / arm64, Apple M5 Max, 18 logical cores, 128 GiB RAM
- Node.js: v22.23.0
- Load average (1/5/15 min): start 6.59 / 8.63 / 8.20, end 11.05 / 9.42 / 8.58
- Ports: Go 127.0.0.1:18090, Rust 127.0.0.1:18091

## Servers

| Role | Binary | Self-reported version | Source / SHA-256 |
| --- | --- | --- | --- |
| Go PocketBase (oracle) | `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` | `pocketbase-go version (untracked)` | `v0.42.3-1-g022d53e` / `d4ed028013de3d58…` |
| Rust Ferrobase | `/Users/zhangjingshi/Documents/projects/ferrobase/target/release/ferrobase` | `ferrobase version 0.1.0` | `4603eee` / `e1832873ebb8d3ae…` |

## Configuration

| Setting | Value |
| --- | --- |
| Rounds | 3 |
| Concurrency levels | 1, 8, 32 |
| Measured duration (timed cells) | 1200 ms |
| Warmup duration (timed cells) | 500 ms |
| Read collection records | 500 |
| Update pool records | 200 |
| Delete workload | 300 deletes (+20 warmup) |
| HTTP keep-alive | yes (node:http Agent, maxSockets = concurrency) |
| Authentication | superuser bench@example.com (Bearer token, same for both) |
| Request timeout | 3000 ms |
| Raw JSON | `docs/bench/compare.json` |

## Method

- Each round starts both servers on brand-new temporary data dirs (one dir per server), binds them to `127.0.0.1`, and waits for `/api/health`.
- Both servers get the same superuser, the same three base collections, the same 500 read records and the same 200 update records, all created over the public REST API.
- The read collection is immutable during the run; create/update/delete use separate collections so read numbers are not polluted.
- Workloads: `GET /api/health`; `GET .../records?perPage=50`; `GET .../records?perPage=50&filter=(category='alpha')&sort=-score`; `POST` create; `PATCH` update (rotating seeded ids); `DELETE` (fresh pool + 20 warmup deletes, 300 measured deletes).
- Every timed cell runs a warmup and then a fixed-duration measurement. Delete is fixed-count, so its req/s is `deletes / elapsed`.
- Server order alternates per cell (`(round + cellIndex) % 2`), so neither server always runs on the warmer machine/cache state.
- Reported `req/s` counts completed HTTP responses; `errors` counts non-2xx responses plus network/timeout errors. Percentiles use completed HTTP responses.
- Headline values are medians across 3 rounds; spread is max−min of the per-round values. A single run is not evidence of a winner.

## Results

Each row aggregates the same cell across rounds. `Spread` is the absolute min–max range of the per-round req/s values; `±%` is (max−min)/median.

### Concurrency 1

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 15,369 | 14,886–15,633 | 4.9% | 0.060 | 0.090 | 0.200 | 0 (0.00%) | 55,069 |
| GET /api/health | Rust Ferrobase | 18,153 | 17,956–18,662 | 3.9% | 0.050 | 0.070 | 0.110 | 0 (0.00%) | 65,727 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 2,250 | 2,218–2,274 | 2.5% | 0.370 | 0.870 | 1.010 | 0 (0.00%) | 8,092 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 4,770 | 4,657–4,794 | 2.9% | 0.200 | 0.250 | 0.330 | 0 (0.00%) | 17,067 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 1,817 | 1,780–1,823 | 2.4% | 0.480 | 0.960 | 1.080 | 0 (0.00%) | 6,505 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 3,369 | 3,312–3,782 | 14.0% | 0.290 | 0.330 | 0.380 | 0 (0.00%) | 12,557 |
| POST /api/collections/bench_write/records | Go PocketBase | 5,507 | 5,408–5,526 | 2.2% | 0.160 | 0.330 | 0.570 | 0 (0.00%) | 19,731 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 7,244 | 6,952–7,267 | 4.4% | 0.130 | 0.170 | 0.250 | 0 (0.00%) | 25,757 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 4,306 | 4,263–4,356 | 2.2% | 0.200 | 0.420 | 0.710 | 0 (0.00%) | 15,512 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 7,016 | 6,817–7,072 | 3.6% | 0.130 | 0.170 | 0.220 | 0 (0.00%) | 25,087 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 5,333 | 5,235–5,416 | 3.4% | 0.160 | 0.230 | 0.590 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,839 | 2,813–2,874 | 2.2% | 0.330 | 0.460 | 0.640 | 0 (0.00%) | 900 |

### Concurrency 8

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 38,306 | 35,864–44,584 | 22.8% | 0.180 | 0.370 | 0.530 | 0 (0.00%) | 142,517 |
| GET /api/health | Rust Ferrobase | 44,174 | 37,600–45,290 | 17.4% | 0.160 | 0.310 | 0.460 | 0 (0.00%) | 152,489 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 4,826 | 4,631–6,967 | 48.4% | 1.610 | 2.500 | 3.150 | 0 (0.00%) | 19,729 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 13,357 | 11,309–13,489 | 16.3% | 0.580 | 0.840 | 0.990 | 0 (0.00%) | 45,805 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 3,921 | 3,828–4,052 | 5.7% | 1.940 | 3.060 | 3.890 | 0 (0.00%) | 14,181 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 11,090 | 10,356–11,304 | 8.6% | 0.680 | 1.040 | 1.310 | 0 (0.00%) | 39,318 |
| POST /api/collections/bench_write/records | Go PocketBase | 9,790 | 8,905–9,831 | 9.5% | 0.670 | 1.780 | 3.140 | 0 (0.00%) | 34,246 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 14,039 | 13,176–14,142 | 6.9% | 0.500 | 0.740 | 2.910 | 0 (0.00%) | 49,667 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 7,635 | 7,598–7,710 | 1.5% | 0.930 | 1.950 | 2.580 | 0 (0.00%) | 27,548 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 13,486 | 13,238–13,532 | 2.2% | 0.570 | 0.770 | 1.030 | 0 (0.00%) | 48,323 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 10,392 | 8,782–11,270 | 23.9% | 0.600 | 1.820 | 2.730 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,869 | 2,823–2,900 | 2.7% | 2.560 | 4.110 | 5.060 | 0 (0.00%) | 900 |

### Concurrency 32

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 36,060 | 33,851–36,225 | 6.6% | 0.800 | 1.510 | 1.900 | 0 (0.00%) | 127,408 |
| GET /api/health | Rust Ferrobase | 37,845 | 33,043–46,781 | 36.3% | 0.760 | 1.430 | 1.860 | 0 (0.00%) | 141,265 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 6,652 | 6,572–7,911 | 20.1% | 3.830 | 12.350 | 19.830 | 0 (0.00%) | 25,411 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 19,463 | 17,309–19,859 | 13.1% | 1.400 | 3.280 | 5.220 | 0 (0.00%) | 68,023 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 5,417 | 5,137–5,549 | 7.6% | 3.920 | 19.240 | 27.470 | 0 (0.00%) | 19,433 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 13,979 | 13,284–14,699 | 10.1% | 1.830 | 4.560 | 9.760 | 0 (0.00%) | 50,418 |
| POST /api/collections/bench_write/records | Go PocketBase | 9,650 | 9,517–9,846 | 3.4% | 2.350 | 9.490 | 14.100 | 0 (0.00%) | 34,882 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 13,178 | 11,664–13,421 | 13.3% | 2.110 | 5.760 | 7.030 | 0 (0.00%) | 45,985 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 8,011 | 7,817–8,442 | 7.8% | 2.920 | 10.800 | 16.250 | 0 (0.00%) | 29,190 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 13,560 | 13,459–13,934 | 3.5% | 2.320 | 2.820 | 3.160 | 0 (0.00%) | 49,214 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 8,561 | 7,925–9,211 | 15.0% | 2.530 | 10.870 | 14.730 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,711 | 2,635–2,926 | 10.7% | 10.700 | 16.190 | 16.870 | 0 (0.00%) | 900 |

### Paired comparison

| Conc. | Workload | Go median req/s | Rust median req/s | Median paired ratio (Rust/Go) | Ratio range | Direction across rounds |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | GET /api/health | 15,369 | 18,153 | 1.19× | 1.18–1.21 | Rust faster in 3/3 rounds |
| 1 | GET /api/collections/bench_read/records?perPage=50 | 2,250 | 4,770 | 2.11× | 2.10–2.12 | Rust faster in 3/3 rounds |
| 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,817 | 3,369 | 1.86× | 1.85–2.08 | Rust faster in 3/3 rounds |
| 1 | POST /api/collections/bench_write/records | 5,507 | 7,244 | 1.31× | 1.26–1.34 | Rust faster in 3/3 rounds |
| 1 | PATCH /api/collections/bench_update/records/{id} | 4,306 | 7,016 | 1.61× | 1.60–1.64 | Rust faster in 3/3 rounds |
| 1 | DELETE /api/collections/bench_write/records/{id} | 5,333 | 2,839 | 0.54× | 0.52–0.54 | Go faster in 3/3 rounds |
| 8 | GET /api/health | 38,306 | 44,174 | 1.02× | 0.98–1.23 | mixed (Rust faster 1/3, Go faster 0/3) |
| 8 | GET /api/collections/bench_read/records?perPage=50 | 4,826 | 13,357 | 2.79× | 1.62–2.88 | Rust faster in 3/3 rounds |
| 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,921 | 11,090 | 2.79× | 2.64–2.90 | Rust faster in 3/3 rounds |
| 8 | POST /api/collections/bench_write/records | 9,790 | 14,039 | 1.44× | 1.43–1.48 | Rust faster in 3/3 rounds |
| 8 | PATCH /api/collections/bench_update/records/{id} | 7,635 | 13,486 | 1.75× | 1.73–1.78 | Rust faster in 3/3 rounds |
| 8 | DELETE /api/collections/bench_write/records/{id} | 10,392 | 2,869 | 0.27× | 0.26–0.33 | Go faster in 3/3 rounds |
| 32 | GET /api/health | 36,060 | 37,845 | 1.04× | 0.98–1.30 | mixed (Rust faster 2/3, Go faster 1/3) |
| 32 | GET /api/collections/bench_read/records?perPage=50 | 6,652 | 19,463 | 2.93× | 2.19–3.02 | Rust faster in 3/3 rounds |
| 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,417 | 13,979 | 2.59× | 2.58–2.65 | Rust faster in 3/3 rounds |
| 32 | POST /api/collections/bench_write/records | 9,650 | 13,178 | 1.36× | 1.23–1.37 | Rust faster in 3/3 rounds |
| 32 | PATCH /api/collections/bench_update/records/{id} | 8,011 | 13,560 | 1.69× | 1.65–1.72 | Rust faster in 3/3 rounds |
| 32 | DELETE /api/collections/bench_write/records/{id} | 8,561 | 2,711 | 0.32× | 0.31–0.34 | Go faster in 3/3 rounds |

The ratio column is the median of the **per-round paired ratios** (Rust req/s ÷ Go req/s measured back-to-back in the same round), not the ratio of the two medians. Pairing cancels machine-wide drift between rounds; the range shows how stable the ratio is. A ratio above 1 means Ferrobase handled more requests per second; direction counts rounds outside the ±2% band. Only a direction that is consistent in all 3 rounds should be read as a signal; otherwise the difference is within run-to-run noise.

<details>
<summary>Per-round paired ratios</summary>

| Round | Conc. | Workload | Go req/s | Rust req/s | Rust/Go | Faster |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 | GET /api/health | 14,886 | 17,956 | 1.206× | Rust |
| 2 | 1 | GET /api/health | 15,633 | 18,662 | 1.194× | Rust |
| 3 | 1 | GET /api/health | 15,369 | 18,153 | 1.181× | Rust |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | 2,218 | 4,657 | 2.100× | Rust |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | 2,274 | 4,794 | 2.108× | Rust |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | 2,250 | 4,770 | 2.120× | Rust |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,780 | 3,312 | 1.861× | Rust |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,823 | 3,782 | 2.075× | Rust |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,817 | 3,369 | 1.853× | Rust |
| 1 | 1 | POST /api/collections/bench_write/records | 5,507 | 6,952 | 1.262× | Rust |
| 2 | 1 | POST /api/collections/bench_write/records | 5,526 | 7,267 | 1.315× | Rust |
| 3 | 1 | POST /api/collections/bench_write/records | 5,408 | 7,244 | 1.339× | Rust |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | 4,356 | 7,016 | 1.610× | Rust |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | 4,306 | 7,072 | 1.642× | Rust |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | 4,263 | 6,817 | 1.599× | Rust |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,333 | 2,874 | 0.539× | Go |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,416 | 2,839 | 0.524× | Go |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,235 | 2,813 | 0.537× | Go |
| 1 | 8 | GET /api/health | 44,584 | 45,290 | 1.016× | tie |
| 2 | 8 | GET /api/health | 35,864 | 44,174 | 1.232× | Rust |
| 3 | 8 | GET /api/health | 38,306 | 37,600 | 0.982× | tie |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | 4,631 | 13,357 | 2.884× | Rust |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | 6,967 | 11,309 | 1.623× | Rust |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | 4,826 | 13,489 | 2.795× | Rust |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,828 | 11,090 | 2.897× | Rust |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,921 | 10,356 | 2.641× | Rust |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 4,052 | 11,304 | 2.790× | Rust |
| 1 | 8 | POST /api/collections/bench_write/records | 9,831 | 14,039 | 1.428× | Rust |
| 2 | 8 | POST /api/collections/bench_write/records | 8,905 | 13,176 | 1.480× | Rust |
| 3 | 8 | POST /api/collections/bench_write/records | 9,790 | 14,142 | 1.444× | Rust |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | 7,710 | 13,486 | 1.749× | Rust |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | 7,635 | 13,238 | 1.734× | Rust |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | 7,598 | 13,532 | 1.781× | Rust |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | 11,270 | 2,869 | 0.255× | Go |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | 8,782 | 2,900 | 0.330× | Go |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | 10,392 | 2,823 | 0.272× | Go |
| 1 | 32 | GET /api/health | 33,851 | 33,043 | 0.976× | Go |
| 2 | 32 | GET /api/health | 36,060 | 46,781 | 1.297× | Rust |
| 3 | 32 | GET /api/health | 36,225 | 37,845 | 1.045× | Rust |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | 6,572 | 19,859 | 3.022× | Rust |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | 7,911 | 17,309 | 2.188× | Rust |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | 6,652 | 19,463 | 2.926× | Rust |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,549 | 14,699 | 2.649× | Rust |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,137 | 13,284 | 2.586× | Rust |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,417 | 13,979 | 2.581× | Rust |
| 1 | 32 | POST /api/collections/bench_write/records | 9,517 | 11,664 | 1.226× | Rust |
| 2 | 32 | POST /api/collections/bench_write/records | 9,846 | 13,421 | 1.363× | Rust |
| 3 | 32 | POST /api/collections/bench_write/records | 9,650 | 13,178 | 1.366× | Rust |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | 8,442 | 13,934 | 1.651× | Rust |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | 8,011 | 13,560 | 1.693× | Rust |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | 7,817 | 13,459 | 1.722× | Rust |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | 9,211 | 2,926 | 0.318× | Go |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | 8,561 | 2,635 | 0.308× | Go |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | 7,925 | 2,711 | 0.342× | Go |

</details>

<details>
<summary>Per-round raw results</summary>

| Round | Conc. | Workload | Server | req/s | p50 ms | p95 ms | p99 ms | Errors | Elapsed ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 | GET /api/health | Go | 14,886 | 0.057 | 0.108 | 0.201 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/health | Rust | 17,956 | 0.050 | 0.070 | 0.114 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,657 | 0.205 | 0.250 | 0.342 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 2,218 | 0.370 | 0.892 | 1.013 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,780 | 0.489 | 1.002 | 1.128 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,312 | 0.293 | 0.332 | 0.434 | 0 (0.00%) | 1,200 |
| 1 | 1 | POST /api/collections/bench_write/records | Rust | 6,952 | 0.131 | 0.179 | 0.291 | 0 (0.00%) | 1,200 |
| 1 | 1 | POST /api/collections/bench_write/records | Go | 5,507 | 0.156 | 0.333 | 0.566 | 0 (0.00%) | 1,200 |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 4,356 | 0.201 | 0.403 | 0.705 | 0 (0.00%) | 1,200 |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 7,016 | 0.134 | 0.170 | 0.224 | 0 (0.00%) | 1,200 |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,874 | 0.325 | 0.426 | 0.607 | 0 (0.00%) | 104 |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,333 | 0.165 | 0.234 | 0.694 | 0 (0.00%) | 56 |
| 1 | 8 | GET /api/health | Go | 44,584 | 0.157 | 0.311 | 0.442 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/health | Rust | 45,290 | 0.156 | 0.304 | 0.427 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 13,357 | 0.576 | 0.843 | 0.981 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 4,631 | 1.678 | 2.601 | 3.146 | 0 (0.00%) | 1,202 |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 3,828 | 1.996 | 3.216 | 3.888 | 0 (0.00%) | 1,202 |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 11,090 | 0.684 | 1.037 | 1.315 | 0 (0.00%) | 1,201 |
| 1 | 8 | POST /api/collections/bench_write/records | Rust | 14,039 | 0.505 | 0.738 | 2.913 | 0 (0.00%) | 1,200 |
| 1 | 8 | POST /api/collections/bench_write/records | Go | 9,831 | 0.670 | 1.782 | 2.881 | 0 (0.00%) | 1,200 |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 7,710 | 0.919 | 1.943 | 2.580 | 0 (0.00%) | 1,201 |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 13,486 | 0.575 | 0.762 | 0.989 | 0 (0.00%) | 1,200 |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,869 | 2.562 | 4.041 | 4.299 | 0 (0.00%) | 105 |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 11,270 | 0.596 | 1.521 | 1.953 | 0 (0.00%) | 27 |
| 1 | 32 | GET /api/health | Go | 33,851 | 0.843 | 1.608 | 2.087 | 0 (0.00%) | 1,200 |
| 1 | 32 | GET /api/health | Rust | 33,043 | 0.823 | 1.717 | 2.661 | 0 (0.00%) | 1,200 |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 19,859 | 1.403 | 2.997 | 4.325 | 0 (0.00%) | 1,201 |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 6,572 | 3.829 | 12.345 | 19.830 | 0 (0.00%) | 1,202 |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 5,549 | 3.925 | 19.235 | 27.504 | 0 (0.00%) | 1,205 |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 14,699 | 1.834 | 4.232 | 6.367 | 0 (0.00%) | 1,201 |
| 1 | 32 | POST /api/collections/bench_write/records | Rust | 11,664 | 2.420 | 6.409 | 7.585 | 0 (0.00%) | 1,202 |
| 1 | 32 | POST /api/collections/bench_write/records | Go | 9,517 | 2.391 | 9.513 | 13.962 | 0 (0.00%) | 1,203 |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 8,442 | 2.802 | 10.157 | 15.621 | 0 (0.00%) | 1,202 |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 13,934 | 2.259 | 2.797 | 3.156 | 0 (0.00%) | 1,201 |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,926 | 10.339 | 13.260 | 14.035 | 0 (0.00%) | 103 |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 9,211 | 2.271 | 10.866 | 13.868 | 0 (0.00%) | 33 |
| 2 | 1 | GET /api/health | Rust | 18,662 | 0.048 | 0.067 | 0.084 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/health | Go | 15,633 | 0.056 | 0.082 | 0.181 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 2,274 | 0.365 | 0.872 | 1.000 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,794 | 0.200 | 0.243 | 0.286 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,782 | 0.256 | 0.301 | 0.352 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,823 | 0.483 | 0.962 | 1.079 | 0 (0.00%) | 1,200 |
| 2 | 1 | POST /api/collections/bench_write/records | Go | 5,526 | 0.156 | 0.323 | 0.563 | 0 (0.00%) | 1,200 |
| 2 | 1 | POST /api/collections/bench_write/records | Rust | 7,267 | 0.127 | 0.165 | 0.234 | 0 (0.00%) | 1,200 |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 7,072 | 0.134 | 0.169 | 0.223 | 0 (0.00%) | 1,200 |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 4,306 | 0.204 | 0.418 | 0.707 | 0 (0.00%) | 1,200 |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,416 | 0.163 | 0.232 | 0.495 | 0 (0.00%) | 55 |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,839 | 0.327 | 0.460 | 0.644 | 0 (0.00%) | 106 |
| 2 | 8 | GET /api/health | Rust | 44,174 | 0.155 | 0.310 | 0.459 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET /api/health | Go | 35,864 | 0.197 | 0.397 | 0.554 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 6,967 | 0.878 | 2.429 | 3.483 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 11,309 | 0.643 | 1.094 | 1.782 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 10,356 | 0.738 | 1.078 | 1.364 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 3,921 | 1.943 | 3.059 | 4.033 | 0 (0.00%) | 1,202 |
| 2 | 8 | POST /api/collections/bench_write/records | Go | 8,905 | 0.725 | 2.037 | 3.331 | 0 (0.00%) | 1,200 |
| 2 | 8 | POST /api/collections/bench_write/records | Rust | 13,176 | 0.541 | 0.788 | 2.888 | 0 (0.00%) | 1,201 |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 13,238 | 0.585 | 0.773 | 1.030 | 0 (0.00%) | 1,200 |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 7,635 | 0.930 | 1.948 | 2.552 | 0 (0.00%) | 1,201 |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 8,782 | 0.742 | 2.201 | 3.245 | 0 (0.00%) | 34 |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,900 | 2.606 | 4.113 | 5.444 | 0 (0.00%) | 103 |
| 2 | 32 | GET /api/health | Rust | 46,781 | 0.612 | 1.193 | 1.452 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET /api/health | Go | 36,060 | 0.799 | 1.511 | 1.883 | 0 (0.00%) | 1,200 |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 7,911 | 2.510 | 13.543 | 24.118 | 0 (0.00%) | 1,202 |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 17,309 | 1.564 | 3.712 | 5.217 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 13,284 | 1.868 | 5.124 | 10.097 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 5,137 | 4.332 | 20.087 | 27.471 | 0 (0.00%) | 1,207 |
| 2 | 32 | POST /api/collections/bench_write/records | Go | 9,846 | 2.201 | 9.490 | 14.841 | 0 (0.00%) | 1,202 |
| 2 | 32 | POST /api/collections/bench_write/records | Rust | 13,421 | 2.078 | 5.664 | 6.598 | 0 (0.00%) | 1,202 |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 13,560 | 2.321 | 2.851 | 3.108 | 0 (0.00%) | 1,202 |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 8,011 | 2.924 | 10.801 | 16.246 | 0 (0.00%) | 1,203 |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 8,561 | 2.607 | 9.888 | 14.729 | 0 (0.00%) | 35 |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,635 | 11.532 | 16.190 | 16.866 | 0 (0.00%) | 114 |
| 3 | 1 | GET /api/health | Go | 15,369 | 0.056 | 0.091 | 0.198 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/health | Rust | 18,153 | 0.048 | 0.071 | 0.114 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,770 | 0.199 | 0.247 | 0.329 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 2,250 | 0.368 | 0.868 | 1.016 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,817 | 0.482 | 0.958 | 1.052 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,369 | 0.290 | 0.327 | 0.376 | 0 (0.00%) | 1,200 |
| 3 | 1 | POST /api/collections/bench_write/records | Rust | 7,244 | 0.127 | 0.168 | 0.252 | 0 (0.00%) | 1,200 |
| 3 | 1 | POST /api/collections/bench_write/records | Go | 5,408 | 0.157 | 0.347 | 0.576 | 0 (0.00%) | 1,200 |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 4,263 | 0.202 | 0.438 | 0.738 | 0 (0.00%) | 1,200 |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 6,817 | 0.136 | 0.183 | 0.277 | 0 (0.00%) | 1,200 |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,813 | 0.325 | 0.560 | 0.692 | 0 (0.00%) | 107 |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,235 | 0.164 | 0.290 | 0.594 | 0 (0.00%) | 57 |
| 3 | 8 | GET /api/health | Go | 38,306 | 0.180 | 0.369 | 0.527 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/health | Rust | 37,600 | 0.188 | 0.370 | 0.532 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 13,489 | 0.569 | 0.837 | 0.985 | 0 (0.00%) | 1,201 |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 4,826 | 1.610 | 2.502 | 2.915 | 0 (0.00%) | 1,202 |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 4,052 | 1.907 | 2.900 | 3.587 | 0 (0.00%) | 1,201 |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 11,304 | 0.681 | 0.992 | 1.191 | 0 (0.00%) | 1,201 |
| 3 | 8 | POST /api/collections/bench_write/records | Rust | 14,142 | 0.501 | 0.721 | 2.915 | 0 (0.00%) | 1,202 |
| 3 | 8 | POST /api/collections/bench_write/records | Go | 9,790 | 0.670 | 1.780 | 3.141 | 0 (0.00%) | 1,201 |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 7,598 | 0.931 | 1.954 | 2.613 | 0 (0.00%) | 1,201 |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 13,532 | 0.562 | 0.807 | 1.163 | 0 (0.00%) | 1,200 |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,823 | 2.529 | 4.370 | 5.059 | 0 (0.00%) | 106 |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 10,392 | 0.585 | 1.824 | 2.733 | 0 (0.00%) | 29 |
| 3 | 32 | GET /api/health | Go | 36,225 | 0.793 | 1.506 | 1.900 | 0 (0.00%) | 1,200 |
| 3 | 32 | GET /api/health | Rust | 37,845 | 0.759 | 1.434 | 1.861 | 0 (0.00%) | 1,201 |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 19,463 | 1.301 | 3.283 | 5.983 | 0 (0.00%) | 1,201 |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 6,652 | 3.934 | 11.375 | 19.518 | 0 (0.00%) | 1,202 |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 5,417 | 3.911 | 19.221 | 27.365 | 0 (0.00%) | 1,208 |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 13,979 | 1.788 | 4.559 | 9.758 | 0 (0.00%) | 1,202 |
| 3 | 32 | POST /api/collections/bench_write/records | Rust | 13,178 | 2.109 | 5.758 | 7.026 | 0 (0.00%) | 1,202 |
| 3 | 32 | POST /api/collections/bench_write/records | Go | 9,650 | 2.345 | 9.485 | 14.095 | 0 (0.00%) | 1,203 |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 7,817 | 2.989 | 11.002 | 16.941 | 0 (0.00%) | 1,203 |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 13,459 | 2.336 | 2.824 | 3.178 | 0 (0.00%) | 1,202 |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,711 | 10.701 | 18.423 | 19.353 | 0 (0.00%) | 111 |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 7,925 | 2.525 | 11.960 | 14.984 | 0 (0.00%) | 38 |

</details>

## Data directories

| Round | Go data dir (after seed → final) | Rust data dir (after seed → final) |
| --- | --- | --- |
| 1 | Go: 5.42 MiB → 111.75 MiB | Rust: 5.45 MiB → 131.17 MiB |
| 2 | Go: 5.41 MiB → 115.21 MiB | Rust: 5.45 MiB → 133.95 MiB |
| 3 | Go: 5.42 MiB → 110.58 MiB | Rust: 5.45 MiB → 131.82 MiB |

## Caveats

- Loopback HTTP only: no TLS, no reverse proxy, no network latency. Results measure server + local SQLite work, plus the Node.js client.
- Both servers run with their default request logging/settings. The harness does not tune either one.
- The Node.js client is a single process; at high concurrency it can become the bottleneck and compress differences.
- Rounds run sequentially on one machine, so thermal/frequency drift and background load remain possible. Alternating order and reporting spread mitigate, but do not eliminate, that bias.
- Percentiles are nearest-rank over the requests completed in the measured window; delete cells are fixed-count and therefore shorter at low latency.
- The collections intentionally omit `created`/`updated` autodate fields (PocketBase rejects `sort=-created` without them); sorting uses the numeric `score` field.
- Use at least three rounds before drawing conclusions. This file reports medians and spread rather than a single-run winner.

