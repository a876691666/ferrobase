# Rust Ferrobase vs Go PocketBase benchmark

Identical HTTP workloads, keep-alive, separate fresh data dirs, loopback only. The harness alternates which server runs first cell-by-cell and repeats every measurement for 3 rounds.

- Generated: 2026-12-01T11:00:55.326Z (Asia/Shanghai)
- Command: `/Users/zhangjingshi/n/bin/node /private/tmp/ferrobase-bench/tools/bench/compare.mjs --rounds 3 --concurrency 1,8,32 --out docs/bench/compare` (npm: `npm run bench:compare -- --rounds 3 --concurrency 1,8,32 --out docs/bench/compare`)
- Working directory: `/private/tmp/ferrobase-bench`
- Harness commit: `3e7a59fe5c1ffcb973171b3d28f8fd25a99176ce` on `bench-work` (`3e7a59f`) — working tree dirty at measurement (results not yet committed)
- Host: ProductName:		macOS; ProductVersion:		26.4; BuildVersion:		25E246 / arm64, Apple M5 Max, 18 logical cores, 128 GiB RAM
- Node.js: v22.23.0
- Load average (1/5/15 min): start 10.01 / 10.08 / 8.26, end 18.31 / 12.76 / 9.60
- Ports: Go 127.0.0.1:18090, Rust 127.0.0.1:18091

## Servers

| Role | Binary | Self-reported version | Source / SHA-256 |
| --- | --- | --- | --- |
| Go PocketBase (oracle) | `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` | `pocketbase-go version (untracked)` | `v0.42.3-1-g022d53e` / `d4ed028013de3d58…` |
| Rust Ferrobase | `/Users/zhangjingshi/Documents/projects/ferrobase/target/release/ferrobase` | `ferrobase version 0.1.0` | `3e7a59f` / `671166646df65594…` |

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
| GET /api/health | Go PocketBase | 14,739 | 7,006–16,004 | 61.1% | 0.060 | 0.110 | 0.210 | 0 (0.00%) | 45,304 |
| GET /api/health | Rust Ferrobase | 17,792 | 11,173–19,248 | 45.4% | 0.050 | 0.080 | 0.140 | 0 (0.00%) | 57,858 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 1,382 | 834–2,308 | 106.7% | 0.610 | 1.310 | 1.560 | 0 (0.00%) | 5,430 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 2,436 | 1,509–4,736 | 132.5% | 0.360 | 0.660 | 0.850 | 0 (0.00%) | 10,419 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 1,553 | 1,178–1,865 | 44.2% | 0.540 | 1.170 | 1.420 | 0 (0.00%) | 5,517 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 3,417 | 3,274–3,439 | 4.8% | 0.290 | 0.320 | 0.370 | 0 (0.00%) | 12,156 |
| POST /api/collections/bench_write/records | Go PocketBase | 3,522 | 1,381–5,703 | 122.7% | 0.220 | 0.610 | 0.940 | 0 (0.00%) | 12,733 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 5,708 | 4,202–7,169 | 52.0% | 0.150 | 0.300 | 0.500 | 0 (0.00%) | 20,499 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 4,080 | 1,820–4,446 | 64.4% | 0.210 | 0.470 | 0.740 | 0 (0.00%) | 12,427 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 3,942 | 1,489–6,214 | 119.9% | 0.200 | 0.480 | 0.640 | 0 (0.00%) | 13,975 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 5,082 | 1,859–5,565 | 72.9% | 0.170 | 0.290 | 0.640 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,859 | 925–2,874 | 68.2% | 0.330 | 0.480 | 0.590 | 0 (0.00%) | 900 |

### Concurrency 8

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 25,986 | 25,968–39,528 | 52.2% | 0.240 | 0.550 | 0.860 | 0 (0.00%) | 109,791 |
| GET /api/health | Rust Ferrobase | 28,672 | 27,615–49,127 | 75.0% | 0.240 | 0.540 | 0.840 | 0 (0.00%) | 126,513 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 4,751 | 3,854–5,279 | 30.0% | 1.570 | 3.200 | 4.620 | 0 (0.00%) | 16,673 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 10,037 | 9,515–11,614 | 20.9% | 0.690 | 1.520 | 2.440 | 0 (0.00%) | 37,414 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 4,342 | 3,856–4,522 | 15.3% | 1.780 | 2.750 | 3.750 | 0 (0.00%) | 15,284 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 10,022 | 8,347–11,463 | 31.1% | 0.760 | 1.140 | 1.440 | 0 (0.00%) | 35,817 |
| POST /api/collections/bench_write/records | Go PocketBase | 9,934 | 8,064–10,732 | 26.9% | 0.680 | 1.750 | 2.780 | 0 (0.00%) | 34,492 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 13,752 | 9,453–15,255 | 42.2% | 0.530 | 0.700 | 2.850 | 0 (0.00%) | 46,173 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 7,588 | 7,179–8,961 | 23.5% | 0.930 | 2.010 | 2.680 | 0 (0.00%) | 28,493 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 12,888 | 12,801–14,281 | 11.5% | 0.590 | 0.810 | 1.100 | 0 (0.00%) | 47,982 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 7,910 | 6,896–10,023 | 39.5% | 0.850 | 2.260 | 3.210 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 1,120 | 904–1,288 | 34.3% | 7.050 | 8.800 | 10.050 | 0 (0.00%) | 900 |

### Concurrency 32

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 35,793 | 34,497–39,400 | 13.7% | 0.790 | 1.520 | 1.980 | 0 (0.00%) | 131,670 |
| GET /api/health | Rust Ferrobase | 37,840 | 35,938–38,136 | 5.8% | 0.770 | 1.450 | 1.950 | 0 (0.00%) | 134,354 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 8,068 | 6,711–8,842 | 26.4% | 3.310 | 11.080 | 17.780 | 0 (0.00%) | 28,537 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 19,066 | 18,531–21,449 | 15.3% | 1.370 | 3.220 | 5.220 | 0 (0.00%) | 70,910 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 5,606 | 4,992–6,539 | 27.6% | 3.910 | 18.970 | 27.560 | 0 (0.00%) | 20,698 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 15,966 | 12,729–17,256 | 28.4% | 1.770 | 3.820 | 5.550 | 0 (0.00%) | 55,192 |
| POST /api/collections/bench_write/records | Go PocketBase | 8,591 | 7,489–8,876 | 16.1% | 2.640 | 10.640 | 15.980 | 0 (0.00%) | 30,023 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 10,516 | 10,145–11,087 | 9.0% | 2.730 | 6.530 | 7.320 | 0 (0.00%) | 38,157 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 7,508 | 6,214–8,490 | 30.3% | 3.090 | 11.360 | 17.210 | 0 (0.00%) | 26,732 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 12,858 | 9,772–14,067 | 33.4% | 2.400 | 3.170 | 5.060 | 0 (0.00%) | 44,093 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 8,245 | 5,716–8,299 | 31.3% | 2.780 | 10.500 | 14.900 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 1,574 | 1,125–1,880 | 48.0% | 19.570 | 28.240 | 34.310 | 0 (0.00%) | 900 |

### Paired comparison

| Conc. | Workload | Go median req/s | Rust median req/s | Median paired ratio (Rust/Go) | Ratio range | Direction across rounds |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | GET /api/health | 14,739 | 17,792 | 1.21× | 1.20–1.59 | Rust faster in 3/3 rounds |
| 1 | GET /api/collections/bench_read/records?perPage=50 | 1,382 | 2,436 | 1.81× | 1.76–2.05 | Rust faster in 3/3 rounds |
| 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,553 | 3,417 | 2.11× | 1.84–2.90 | Rust faster in 3/3 rounds |
| 1 | POST /api/collections/bench_write/records | 3,522 | 5,708 | 1.62× | 1.26–3.04 | Rust faster in 3/3 rounds |
| 1 | PATCH /api/collections/bench_update/records/{id} | 4,080 | 3,942 | 0.97× | 0.82–1.40 | mixed (Rust faster 1/3, Go faster 2/3) |
| 1 | DELETE /api/collections/bench_write/records/{id} | 5,082 | 2,859 | 0.52× | 0.50–0.56 | Go faster in 3/3 rounds |
| 8 | GET /api/health | 25,986 | 28,672 | 1.10× | 1.06–1.24 | Rust faster in 3/3 rounds |
| 8 | GET /api/collections/bench_read/records?perPage=50 | 4,751 | 10,037 | 2.20× | 2.00–2.60 | Rust faster in 3/3 rounds |
| 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 4,342 | 10,022 | 2.54× | 1.92–2.60 | Rust faster in 3/3 rounds |
| 8 | POST /api/collections/bench_write/records | 9,934 | 13,752 | 1.28× | 0.95–1.89 | mixed (Rust faster 2/3, Go faster 1/3) |
| 8 | PATCH /api/collections/bench_update/records/{id} | 7,588 | 12,888 | 1.69× | 1.59–1.79 | Rust faster in 3/3 rounds |
| 8 | DELETE /api/collections/bench_write/records/{id} | 7,910 | 1,120 | 0.13× | 0.13–0.14 | Go faster in 3/3 rounds |
| 32 | GET /api/health | 35,793 | 37,840 | 1.00× | 0.97–1.10 | mixed (Rust faster 1/3, Go faster 1/3) |
| 32 | GET /api/collections/bench_read/records?perPage=50 | 8,068 | 19,066 | 2.66× | 2.16–2.76 | Rust faster in 3/3 rounds |
| 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,606 | 15,966 | 2.64× | 2.55–2.85 | Rust faster in 3/3 rounds |
| 32 | POST /api/collections/bench_write/records | 8,591 | 10,516 | 1.25× | 1.18–1.40 | Rust faster in 3/3 rounds |
| 32 | PATCH /api/collections/bench_update/records/{id} | 7,508 | 12,858 | 1.57× | 1.51–1.87 | Rust faster in 3/3 rounds |
| 32 | DELETE /api/collections/bench_write/records/{id} | 8,245 | 1,574 | 0.20× | 0.19–0.23 | Go faster in 3/3 rounds |

The ratio column is the median of the **per-round paired ratios** (Rust req/s ÷ Go req/s measured back-to-back in the same round), not the ratio of the two medians. Pairing cancels machine-wide drift between rounds; the range shows how stable the ratio is. A ratio above 1 means Ferrobase handled more requests per second; direction counts rounds outside the ±2% band. Only a direction that is consistent in all 3 rounds should be read as a signal; otherwise the difference is within run-to-run noise.

<details>
<summary>Per-round paired ratios</summary>

| Round | Conc. | Workload | Go req/s | Rust req/s | Rust/Go | Faster |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 | GET /api/health | 16,004 | 19,248 | 1.203× | Rust |
| 2 | 1 | GET /api/health | 7,006 | 11,173 | 1.595× | Rust |
| 3 | 1 | GET /api/health | 14,739 | 17,792 | 1.207× | Rust |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | 2,308 | 4,736 | 2.052× | Rust |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | 834 | 1,509 | 1.809× | Rust |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | 1,382 | 2,436 | 1.763× | Rust |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,865 | 3,439 | 1.844× | Rust |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,553 | 3,274 | 2.108× | Rust |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,178 | 3,417 | 2.900× | Rust |
| 1 | 1 | POST /api/collections/bench_write/records | 5,703 | 7,169 | 1.257× | Rust |
| 2 | 1 | POST /api/collections/bench_write/records | 3,522 | 5,708 | 1.621× | Rust |
| 3 | 1 | POST /api/collections/bench_write/records | 1,381 | 4,202 | 3.042× | Rust |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | 4,446 | 6,214 | 1.398× | Rust |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | 4,080 | 3,942 | 0.966× | Go |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | 1,820 | 1,489 | 0.818× | Go |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,565 | 2,874 | 0.516× | Go |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,082 | 2,859 | 0.563× | Go |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | 1,859 | 925 | 0.497× | Go |
| 1 | 8 | GET /api/health | 39,528 | 49,127 | 1.243× | Rust |
| 2 | 8 | GET /api/health | 25,986 | 28,672 | 1.103× | Rust |
| 3 | 8 | GET /api/health | 25,968 | 27,615 | 1.063× | Rust |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | 3,854 | 10,037 | 2.604× | Rust |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | 5,279 | 11,614 | 2.200× | Rust |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | 4,751 | 9,515 | 2.003× | Rust |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 4,522 | 11,463 | 2.535× | Rust |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,856 | 10,022 | 2.599× | Rust |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 4,342 | 8,347 | 1.923× | Rust |
| 1 | 8 | POST /api/collections/bench_write/records | 10,732 | 13,752 | 1.281× | Rust |
| 2 | 8 | POST /api/collections/bench_write/records | 8,064 | 15,255 | 1.892× | Rust |
| 3 | 8 | POST /api/collections/bench_write/records | 9,934 | 9,453 | 0.952× | Go |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | 8,961 | 14,281 | 1.594× | Rust |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | 7,588 | 12,801 | 1.687× | Rust |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | 7,179 | 12,888 | 1.795× | Rust |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | 10,023 | 1,288 | 0.129× | Go |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | 6,896 | 904 | 0.131× | Go |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | 7,910 | 1,120 | 0.142× | Go |
| 1 | 32 | GET /api/health | 39,400 | 38,136 | 0.968× | Go |
| 2 | 32 | GET /api/health | 34,497 | 37,840 | 1.097× | Rust |
| 3 | 32 | GET /api/health | 35,793 | 35,938 | 1.004× | tie |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | 8,068 | 21,449 | 2.659× | Rust |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | 8,842 | 19,066 | 2.156× | Rust |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | 6,711 | 18,531 | 2.761× | Rust |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 6,539 | 17,256 | 2.639× | Rust |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,606 | 15,966 | 2.848× | Rust |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 4,992 | 12,729 | 2.550× | Rust |
| 1 | 32 | POST /api/collections/bench_write/records | 8,591 | 10,145 | 1.181× | Rust |
| 2 | 32 | POST /api/collections/bench_write/records | 8,876 | 11,087 | 1.249× | Rust |
| 3 | 32 | POST /api/collections/bench_write/records | 7,489 | 10,516 | 1.404× | Rust |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | 7,508 | 14,067 | 1.874× | Rust |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | 8,490 | 12,858 | 1.514× | Rust |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | 6,214 | 9,772 | 1.573× | Rust |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | 8,299 | 1,880 | 0.227× | Go |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | 8,245 | 1,574 | 0.191× | Go |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | 5,716 | 1,125 | 0.197× | Go |

</details>

<details>
<summary>Per-round raw results</summary>

| Round | Conc. | Workload | Server | req/s | p50 ms | p95 ms | p99 ms | Errors | Elapsed ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 | GET /api/health | Go | 16,004 | 0.055 | 0.080 | 0.162 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/health | Rust | 19,248 | 0.045 | 0.069 | 0.107 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,736 | 0.202 | 0.246 | 0.300 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 2,308 | 0.363 | 0.862 | 0.955 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,865 | 0.472 | 0.951 | 1.039 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,439 | 0.291 | 0.323 | 0.360 | 0 (0.00%) | 1,200 |
| 1 | 1 | POST /api/collections/bench_write/records | Rust | 7,169 | 0.128 | 0.171 | 0.236 | 0 (0.00%) | 1,200 |
| 1 | 1 | POST /api/collections/bench_write/records | Go | 5,703 | 0.152 | 0.302 | 0.542 | 0 (0.00%) | 1,200 |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 4,446 | 0.197 | 0.390 | 0.683 | 0 (0.00%) | 1,200 |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 6,214 | 0.136 | 0.190 | 0.347 | 0 (0.00%) | 1,200 |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,874 | 0.317 | 0.483 | 0.594 | 0 (0.00%) | 104 |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,565 | 0.160 | 0.293 | 0.478 | 0 (0.00%) | 54 |
| 1 | 8 | GET /api/health | Go | 39,528 | 0.179 | 0.344 | 0.451 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/health | Rust | 49,127 | 0.139 | 0.269 | 0.365 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 10,037 | 0.686 | 1.522 | 2.442 | 0 (0.00%) | 1,201 |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 3,854 | 1.877 | 3.811 | 5.495 | 0 (0.00%) | 1,201 |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 4,522 | 1.673 | 2.754 | 3.750 | 0 (0.00%) | 1,202 |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 11,463 | 0.674 | 0.954 | 1.111 | 0 (0.00%) | 1,200 |
| 1 | 8 | POST /api/collections/bench_write/records | Rust | 13,752 | 0.528 | 0.695 | 2.852 | 0 (0.00%) | 1,200 |
| 1 | 8 | POST /api/collections/bench_write/records | Go | 10,732 | 0.617 | 1.627 | 2.784 | 0 (0.00%) | 1,201 |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 8,961 | 0.784 | 1.649 | 2.162 | 0 (0.00%) | 1,201 |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 14,281 | 0.542 | 0.694 | 0.891 | 0 (0.00%) | 1,200 |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 1,288 | 6.044 | 7.660 | 8.880 | 0 (0.00%) | 233 |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 10,023 | 0.616 | 1.920 | 3.206 | 0 (0.00%) | 30 |
| 1 | 32 | GET /api/health | Go | 39,400 | 0.744 | 1.390 | 1.692 | 0 (0.00%) | 1,200 |
| 1 | 32 | GET /api/health | Rust | 38,136 | 0.771 | 1.453 | 1.737 | 0 (0.00%) | 1,200 |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 21,449 | 1.296 | 2.732 | 3.768 | 0 (0.00%) | 1,201 |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 8,068 | 3.311 | 9.199 | 16.388 | 0 (0.00%) | 1,215 |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 6,539 | 3.219 | 17.019 | 24.613 | 0 (0.00%) | 1,212 |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 17,256 | 1.623 | 3.246 | 5.157 | 0 (0.00%) | 1,201 |
| 1 | 32 | POST /api/collections/bench_write/records | Rust | 10,145 | 2.802 | 7.341 | 8.157 | 0 (0.00%) | 1,202 |
| 1 | 32 | POST /api/collections/bench_write/records | Go | 8,591 | 2.642 | 10.640 | 15.551 | 0 (0.00%) | 1,203 |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 7,508 | 3.088 | 11.360 | 17.214 | 0 (0.00%) | 1,203 |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 14,067 | 2.150 | 3.102 | 5.055 | 0 (0.00%) | 1,201 |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 1,880 | 16.262 | 23.565 | 26.950 | 0 (0.00%) | 160 |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 8,299 | 2.784 | 10.009 | 13.880 | 0 (0.00%) | 36 |
| 2 | 1 | GET /api/health | Rust | 11,173 | 0.058 | 0.201 | 0.393 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/health | Go | 7,006 | 0.087 | 0.348 | 0.851 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 834 | 0.631 | 1.883 | 8.096 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 1,509 | 0.524 | 1.352 | 2.629 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,274 | 0.282 | 0.478 | 0.715 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,553 | 0.535 | 1.173 | 1.424 | 0 (0.00%) | 1,200 |
| 2 | 1 | POST /api/collections/bench_write/records | Go | 3,522 | 0.218 | 0.605 | 0.941 | 0 (0.00%) | 1,201 |
| 2 | 1 | POST /api/collections/bench_write/records | Rust | 5,708 | 0.149 | 0.301 | 0.498 | 0 (0.00%) | 1,200 |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 3,942 | 0.203 | 0.483 | 0.640 | 0 (0.00%) | 1,200 |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 4,080 | 0.207 | 0.475 | 0.742 | 0 (0.00%) | 1,200 |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,082 | 0.171 | 0.278 | 0.645 | 0 (0.00%) | 59 |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,859 | 0.330 | 0.473 | 0.535 | 0 (0.00%) | 105 |
| 2 | 8 | GET /api/health | Rust | 28,672 | 0.243 | 0.541 | 0.843 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET /api/health | Go | 25,986 | 0.271 | 0.584 | 0.865 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 5,279 | 1.235 | 3.198 | 4.478 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 11,614 | 0.654 | 1.003 | 1.278 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 10,022 | 0.761 | 1.136 | 1.441 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 3,856 | 1.976 | 3.153 | 3.798 | 0 (0.00%) | 1,201 |
| 2 | 8 | POST /api/collections/bench_write/records | Go | 8,064 | 0.819 | 2.163 | 3.401 | 0 (0.00%) | 1,201 |
| 2 | 8 | POST /api/collections/bench_write/records | Rust | 15,255 | 0.467 | 0.667 | 2.584 | 0 (0.00%) | 1,200 |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 12,801 | 0.588 | 0.835 | 1.095 | 0 (0.00%) | 1,200 |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 7,588 | 0.925 | 2.010 | 2.683 | 0 (0.00%) | 1,201 |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 6,896 | 0.894 | 2.309 | 4.796 | 0 (0.00%) | 44 |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 904 | 7.961 | 14.490 | 17.760 | 0 (0.00%) | 332 |
| 2 | 32 | GET /api/health | Rust | 37,840 | 0.756 | 1.422 | 1.950 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET /api/health | Go | 34,497 | 0.843 | 1.558 | 1.981 | 0 (0.00%) | 1,200 |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 8,842 | 2.410 | 11.079 | 20.228 | 0 (0.00%) | 1,205 |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 19,066 | 1.403 | 3.218 | 5.219 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 15,966 | 1.771 | 3.824 | 5.551 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 5,606 | 3.907 | 18.965 | 27.555 | 0 (0.00%) | 1,206 |
| 2 | 32 | POST /api/collections/bench_write/records | Go | 8,876 | 2.514 | 10.281 | 15.981 | 0 (0.00%) | 1,202 |
| 2 | 32 | POST /api/collections/bench_write/records | Rust | 11,087 | 2.594 | 6.534 | 7.163 | 0 (0.00%) | 1,202 |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 12,858 | 2.399 | 3.166 | 3.509 | 0 (0.00%) | 1,201 |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 8,490 | 2.791 | 9.944 | 15.295 | 0 (0.00%) | 1,203 |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 8,245 | 2.755 | 10.504 | 14.896 | 0 (0.00%) | 36 |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 1,574 | 19.568 | 28.239 | 34.314 | 0 (0.00%) | 191 |
| 3 | 1 | GET /api/health | Go | 14,739 | 0.057 | 0.110 | 0.209 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/health | Rust | 17,792 | 0.047 | 0.085 | 0.140 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 2,436 | 0.358 | 0.663 | 0.850 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 1,382 | 0.609 | 1.314 | 1.564 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,178 | 0.777 | 1.464 | 1.810 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,417 | 0.286 | 0.318 | 0.374 | 0 (0.00%) | 1,200 |
| 3 | 1 | POST /api/collections/bench_write/records | Rust | 4,202 | 0.149 | 0.552 | 0.890 | 0 (0.00%) | 1,200 |
| 3 | 1 | POST /api/collections/bench_write/records | Go | 1,381 | 0.507 | 1.592 | 3.611 | 0 (0.00%) | 1,201 |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 1,820 | 0.319 | 1.313 | 4.391 | 0 (0.00%) | 1,206 |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 1,489 | 0.413 | 1.935 | 5.394 | 0 (0.00%) | 1,200 |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 925 | 0.880 | 2.385 | 3.306 | 0 (0.00%) | 324 |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 1,859 | 0.466 | 0.931 | 1.573 | 0 (0.00%) | 161 |
| 3 | 8 | GET /api/health | Go | 25,968 | 0.245 | 0.549 | 1.084 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/health | Rust | 27,615 | 0.256 | 0.577 | 0.866 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 9,515 | 0.736 | 1.517 | 2.557 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 4,751 | 1.566 | 2.565 | 4.616 | 0 (0.00%) | 1,201 |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 4,342 | 1.778 | 2.674 | 3.019 | 0 (0.00%) | 1,202 |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 8,347 | 0.839 | 1.599 | 2.730 | 0 (0.00%) | 1,201 |
| 3 | 8 | POST /api/collections/bench_write/records | Rust | 9,453 | 0.688 | 1.536 | 3.867 | 0 (0.00%) | 1,201 |
| 3 | 8 | POST /api/collections/bench_write/records | Go | 9,934 | 0.675 | 1.748 | 2.653 | 0 (0.00%) | 1,201 |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 7,179 | 0.990 | 2.135 | 2.783 | 0 (0.00%) | 1,201 |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 12,888 | 0.597 | 0.808 | 1.124 | 0 (0.00%) | 1,200 |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 1,120 | 7.049 | 8.798 | 10.054 | 0 (0.00%) | 268 |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 7,910 | 0.848 | 2.257 | 2.874 | 0 (0.00%) | 38 |
| 3 | 32 | GET /api/health | Go | 35,793 | 0.790 | 1.518 | 2.001 | 0 (0.00%) | 1,200 |
| 3 | 32 | GET /api/health | Rust | 35,938 | 0.783 | 1.538 | 1.997 | 0 (0.00%) | 1,200 |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 18,531 | 1.367 | 3.494 | 5.911 | 0 (0.00%) | 1,201 |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 6,711 | 3.886 | 11.246 | 17.779 | 0 (0.00%) | 1,204 |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 4,992 | 4.246 | 21.571 | 28.994 | 0 (0.00%) | 1,204 |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 12,729 | 2.156 | 4.875 | 7.406 | 0 (0.00%) | 1,201 |
| 3 | 32 | POST /api/collections/bench_write/records | Rust | 10,516 | 2.733 | 5.985 | 7.316 | 0 (0.00%) | 1,202 |
| 3 | 32 | POST /api/collections/bench_write/records | Go | 7,489 | 3.072 | 11.975 | 18.122 | 0 (0.00%) | 1,204 |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 6,214 | 3.827 | 13.824 | 21.120 | 0 (0.00%) | 1,205 |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 9,772 | 3.164 | 4.287 | 5.163 | 0 (0.00%) | 1,203 |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 1,125 | 26.374 | 41.219 | 52.418 | 0 (0.00%) | 267 |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 5,716 | 4.335 | 14.968 | 20.031 | 0 (0.00%) | 52 |

</details>

## Data directories

| Round | Go data dir (after seed → final) | Rust data dir (after seed → final) |
| --- | --- | --- |
| 1 | Go: 5.41 MiB → 116.29 MiB | Rust: 5.25 MiB → 115.24 MiB |
| 2 | Go: 5.42 MiB → 98.43 MiB | Rust: 5.25 MiB → 104.27 MiB |
| 3 | Go: 5.42 MiB → 91.47 MiB | Rust: 5.25 MiB → 95.14 MiB |

## Caveats

- Loopback HTTP only: no TLS, no reverse proxy, no network latency. Results measure server + local SQLite work, plus the Node.js client.
- Both servers run with their default request logging/settings. The harness does not tune either one.
- The Node.js client is a single process; at high concurrency it can become the bottleneck and compress differences.
- Rounds run sequentially on one machine, so thermal/frequency drift and background load remain possible. Alternating order and reporting spread mitigate, but do not eliminate, that bias.
- Percentiles are nearest-rank over the requests completed in the measured window; delete cells are fixed-count and therefore shorter at low latency.
- The collections intentionally omit `created`/`updated` autodate fields (PocketBase rejects `sort=-created` without them); sorting uses the numeric `score` field.
- Use at least three rounds before drawing conclusions. This file reports medians and spread rather than a single-run winner.

