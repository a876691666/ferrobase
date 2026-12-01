# Rust Ferrobase vs Go PocketBase benchmark

Identical HTTP workloads, keep-alive, separate fresh data dirs, loopback only. The harness alternates which server runs first cell-by-cell and repeats every measurement for 3 rounds.

- Generated: 2026-12-01T11:25:53.880Z (Asia/Shanghai)
- Command: `/Users/zhangjingshi/n/bin/node /Users/zhangjingshi/Documents/projects/ferrobase/tools/bench/compare.mjs --rounds 3 --concurrency 1,8,32 --out docs/bench/compare` (npm: `npm run bench:compare -- --rounds 3 --concurrency 1,8,32 --out docs/bench/compare`)
- Working directory: `/Users/zhangjingshi/Documents/projects/ferrobase`
- Harness commit: `7847dc9d9082c3ed31f1b7d1fc1c4012b268e034` on `master` (`7847dc9`) — working tree dirty at measurement (results not yet committed)
- Host: ProductName:		macOS; ProductVersion:		26.4; BuildVersion:		25E246 / arm64, Apple M5 Max, 18 logical cores, 128 GiB RAM
- Node.js: v22.23.0
- Load average (1/5/15 min): start 9.00 / 6.67 / 7.05, end 11.04 / 8.63 / 7.79
- Ports: Go 127.0.0.1:18090, Rust 127.0.0.1:18091

## Servers

| Role | Binary | Self-reported version | Source / SHA-256 |
| --- | --- | --- | --- |
| Go PocketBase (oracle) | `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` | `pocketbase-go version (untracked)` | `v0.42.3-1-g022d53e` / `d4ed028013de3d58…` |
| Rust Ferrobase | `/Users/zhangjingshi/Documents/projects/ferrobase/target/release/ferrobase` | `ferrobase version 0.1.0` | `7847dc9` / `1bde7b0158629c9c…` |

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
| GET /api/health | Go PocketBase | 14,368 | 14,170–15,112 | 6.6% | 0.060 | 0.110 | 0.210 | 0 (0.00%) | 52,384 |
| GET /api/health | Rust Ferrobase | 17,603 | 17,467–18,556 | 6.2% | 0.050 | 0.070 | 0.120 | 0 (0.00%) | 64,354 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 1,960 | 1,869–2,258 | 19.9% | 0.420 | 1.010 | 1.200 | 0 (0.00%) | 7,305 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 4,614 | 4,499–4,816 | 6.9% | 0.200 | 0.260 | 0.400 | 0 (0.00%) | 16,718 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 1,723 | 1,581–1,829 | 14.4% | 0.500 | 1.020 | 1.170 | 0 (0.00%) | 6,162 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 3,396 | 3,237–3,667 | 12.7% | 0.290 | 0.330 | 0.430 | 0 (0.00%) | 12,360 |
| POST /api/collections/bench_write/records | Go PocketBase | 5,300 | 5,034–5,482 | 8.5% | 0.160 | 0.350 | 0.610 | 0 (0.00%) | 18,981 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 6,966 | 6,774–7,252 | 6.9% | 0.130 | 0.180 | 0.280 | 0 (0.00%) | 25,193 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 3,974 | 3,934–3,990 | 1.4% | 0.220 | 0.450 | 0.800 | 0 (0.00%) | 14,279 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 6,792 | 6,114–6,937 | 12.1% | 0.140 | 0.180 | 0.260 | 0 (0.00%) | 23,814 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 5,093 | 4,951–5,373 | 8.3% | 0.170 | 0.300 | 0.670 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,710 | 2,546–2,773 | 8.4% | 0.330 | 0.580 | 0.720 | 0 (0.00%) | 900 |

### Concurrency 8

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 32,475 | 26,822–44,237 | 53.6% | 0.220 | 0.450 | 0.630 | 0 (0.00%) | 124,261 |
| GET /api/health | Rust Ferrobase | 36,990 | 32,786–44,191 | 30.8% | 0.190 | 0.370 | 0.520 | 0 (0.00%) | 136,776 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 4,796 | 4,040–5,740 | 35.5% | 1.610 | 2.980 | 4.480 | 0 (0.00%) | 17,509 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 11,438 | 10,876–12,283 | 12.3% | 0.640 | 1.060 | 1.660 | 0 (0.00%) | 41,534 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 3,865 | 3,769–3,990 | 5.7% | 1.980 | 3.160 | 3.820 | 0 (0.00%) | 13,970 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 9,888 | 9,675–10,948 | 12.9% | 0.750 | 1.200 | 1.960 | 0 (0.00%) | 36,629 |
| POST /api/collections/bench_write/records | Go PocketBase | 9,440 | 8,110–10,405 | 24.3% | 0.690 | 1.840 | 3.090 | 0 (0.00%) | 33,568 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 12,233 | 11,355–13,650 | 18.8% | 0.580 | 0.910 | 2.930 | 0 (0.00%) | 44,711 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 6,987 | 6,639–7,546 | 13.0% | 1.000 | 2.200 | 2.900 | 0 (0.00%) | 25,428 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 11,449 | 10,957–12,171 | 10.6% | 0.670 | 0.930 | 1.160 | 0 (0.00%) | 41,507 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 9,236 | 4,866–10,388 | 59.8% | 0.700 | 2.210 | 3.630 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,701 | 2,366–2,868 | 18.6% | 2.600 | 5.040 | 5.900 | 0 (0.00%) | 900 |

### Concurrency 32

| Workload | Server | Median req/s | Spread (min–max) | ±% | p50 ms | p95 ms | p99 ms | Errors | Samples |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| GET /api/health | Go PocketBase | 29,468 | 27,640–31,668 | 13.7% | 0.970 | 1.880 | 2.710 | 0 (0.00%) | 106,579 |
| GET /api/health | Rust Ferrobase | 34,967 | 31,188–35,146 | 11.3% | 0.810 | 1.560 | 2.140 | 0 (0.00%) | 121,619 |
| GET /api/collections/bench_read/records?perPage=50 | Go PocketBase | 6,074 | 5,789–6,193 | 6.7% | 4.200 | 13.270 | 21.020 | 0 (0.00%) | 21,767 |
| GET /api/collections/bench_read/records?perPage=50 | Rust Ferrobase | 16,490 | 15,147–19,517 | 26.5% | 1.670 | 3.840 | 5.380 | 0 (0.00%) | 61,450 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go PocketBase | 5,007 | 4,642–5,102 | 9.2% | 4.350 | 20.030 | 28.230 | 0 (0.00%) | 17,836 |
| GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust Ferrobase | 13,275 | 12,311–14,267 | 14.7% | 1.930 | 4.820 | 7.850 | 0 (0.00%) | 47,892 |
| POST /api/collections/bench_write/records | Go PocketBase | 8,864 | 8,484–9,197 | 8.1% | 2.510 | 10.230 | 15.570 | 0 (0.00%) | 31,933 |
| POST /api/collections/bench_write/records | Rust Ferrobase | 11,934 | 11,092–12,057 | 8.1% | 2.370 | 5.840 | 7.470 | 0 (0.00%) | 42,264 |
| PATCH /api/collections/bench_update/records/{id} | Go PocketBase | 7,722 | 7,282–7,897 | 8.0% | 3.040 | 11.130 | 17.190 | 0 (0.00%) | 27,556 |
| PATCH /api/collections/bench_update/records/{id} | Rust Ferrobase | 11,968 | 11,657–12,016 | 3.0% | 2.630 | 3.330 | 3.690 | 0 (0.00%) | 42,837 |
| DELETE /api/collections/bench_write/records/{id} | Go PocketBase | 8,101 | 7,094–8,400 | 16.1% | 2.770 | 11.170 | 13.450 | 0 (0.00%) | 900 |
| DELETE /api/collections/bench_write/records/{id} | Rust Ferrobase | 2,422 | 1,947–2,530 | 24.1% | 13.180 | 18.510 | 20.050 | 0 (0.00%) | 900 |

### Paired comparison

| Conc. | Workload | Go median req/s | Rust median req/s | Median paired ratio (Rust/Go) | Ratio range | Direction across rounds |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | GET /api/health | 14,368 | 17,603 | 1.23× | 1.23–1.23 | Rust faster in 3/3 rounds |
| 1 | GET /api/collections/bench_read/records?perPage=50 | 1,960 | 4,614 | 2.35× | 2.13–2.41 | Rust faster in 3/3 rounds |
| 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,723 | 3,396 | 2.05× | 1.86–2.13 | Rust faster in 3/3 rounds |
| 1 | POST /api/collections/bench_write/records | 5,300 | 6,966 | 1.32× | 1.31–1.35 | Rust faster in 3/3 rounds |
| 1 | PATCH /api/collections/bench_update/records/{id} | 3,974 | 6,792 | 1.71× | 1.55–1.74 | Rust faster in 3/3 rounds |
| 1 | DELETE /api/collections/bench_write/records/{id} | 5,093 | 2,710 | 0.52× | 0.51–0.53 | Go faster in 3/3 rounds |
| 8 | GET /api/health | 32,475 | 36,990 | 1.01× | 1.00–1.38 | mixed (Rust faster 1/3, Go faster 0/3) |
| 8 | GET /api/collections/bench_read/records?perPage=50 | 4,796 | 11,438 | 2.56× | 1.90–2.83 | Rust faster in 3/3 rounds |
| 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,865 | 9,888 | 2.57× | 2.56–2.74 | Rust faster in 3/3 rounds |
| 8 | POST /api/collections/bench_write/records | 9,440 | 12,233 | 1.40× | 1.18–1.45 | Rust faster in 3/3 rounds |
| 8 | PATCH /api/collections/bench_update/records/{id} | 6,987 | 11,449 | 1.65× | 1.52–1.74 | Rust faster in 3/3 rounds |
| 8 | DELETE /api/collections/bench_write/records/{id} | 9,236 | 2,701 | 0.28× | 0.26–0.56 | Go faster in 3/3 rounds |
| 32 | GET /api/health | 29,468 | 34,967 | 1.19× | 0.98–1.27 | mixed (Rust faster 2/3, Go faster 0/3) |
| 32 | GET /api/collections/bench_read/records?perPage=50 | 6,074 | 16,490 | 2.85× | 2.45–3.21 | Rust faster in 3/3 rounds |
| 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,007 | 13,275 | 2.80× | 2.46–2.86 | Rust faster in 3/3 rounds |
| 32 | POST /api/collections/bench_write/records | 8,864 | 11,934 | 1.31× | 1.25–1.41 | Rust faster in 3/3 rounds |
| 32 | PATCH /api/collections/bench_update/records/{id} | 7,722 | 11,968 | 1.55× | 1.52–1.60 | Rust faster in 3/3 rounds |
| 32 | DELETE /api/collections/bench_write/records/{id} | 8,101 | 2,422 | 0.31× | 0.23–0.34 | Go faster in 3/3 rounds |

The ratio column is the median of the **per-round paired ratios** (Rust req/s ÷ Go req/s measured back-to-back in the same round), not the ratio of the two medians. Pairing cancels machine-wide drift between rounds; the range shows how stable the ratio is. A ratio above 1 means Ferrobase handled more requests per second; direction counts rounds outside the ±2% band. Only a direction that is consistent in all 3 rounds should be read as a signal; otherwise the difference is within run-to-run noise.

<details>
<summary>Per-round paired ratios</summary>

| Round | Conc. | Workload | Go req/s | Rust req/s | Rust/Go | Faster |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 | GET /api/health | 15,112 | 18,556 | 1.228× | Rust |
| 2 | 1 | GET /api/health | 14,368 | 17,603 | 1.225× | Rust |
| 3 | 1 | GET /api/health | 14,170 | 17,467 | 1.233× | Rust |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | 2,258 | 4,816 | 2.133× | Rust |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | 1,960 | 4,614 | 2.355× | Rust |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | 1,869 | 4,499 | 2.408× | Rust |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,829 | 3,396 | 1.856× | Rust |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,723 | 3,667 | 2.128× | Rust |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 1,581 | 3,237 | 2.047× | Rust |
| 1 | 1 | POST /api/collections/bench_write/records | 5,482 | 7,252 | 1.323× | Rust |
| 2 | 1 | POST /api/collections/bench_write/records | 5,034 | 6,774 | 1.346× | Rust |
| 3 | 1 | POST /api/collections/bench_write/records | 5,300 | 6,966 | 1.314× | Rust |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | 3,990 | 6,937 | 1.738× | Rust |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | 3,934 | 6,114 | 1.554× | Rust |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | 3,974 | 6,792 | 1.709× | Rust |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,093 | 2,710 | 0.532× | Go |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | 4,951 | 2,546 | 0.514× | Go |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | 5,373 | 2,773 | 0.516× | Go |
| 1 | 8 | GET /api/health | 44,237 | 44,191 | 0.999× | tie |
| 2 | 8 | GET /api/health | 26,822 | 36,990 | 1.379× | Rust |
| 3 | 8 | GET /api/health | 32,475 | 32,786 | 1.010× | tie |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | 4,796 | 12,283 | 2.561× | Rust |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | 5,740 | 10,876 | 1.895× | Rust |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | 4,040 | 11,438 | 2.832× | Rust |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,990 | 10,948 | 2.744× | Rust |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,769 | 9,675 | 2.567× | Rust |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 3,865 | 9,888 | 2.558× | Rust |
| 1 | 8 | POST /api/collections/bench_write/records | 9,440 | 13,650 | 1.446× | Rust |
| 2 | 8 | POST /api/collections/bench_write/records | 8,110 | 11,355 | 1.400× | Rust |
| 3 | 8 | POST /api/collections/bench_write/records | 10,405 | 12,233 | 1.176× | Rust |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | 7,546 | 11,449 | 1.517× | Rust |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | 6,639 | 10,957 | 1.650× | Rust |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | 6,987 | 12,171 | 1.742× | Rust |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | 10,388 | 2,868 | 0.276× | Go |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | 4,866 | 2,701 | 0.555× | Go |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | 9,236 | 2,366 | 0.256× | Go |
| 1 | 32 | GET /api/health | 29,468 | 34,967 | 1.187× | Rust |
| 2 | 32 | GET /api/health | 27,640 | 35,146 | 1.272× | Rust |
| 3 | 32 | GET /api/health | 31,668 | 31,188 | 0.985× | tie |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | 6,074 | 19,517 | 3.213× | Rust |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | 6,193 | 15,147 | 2.446× | Rust |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | 5,789 | 16,490 | 2.849× | Rust |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,102 | 14,267 | 2.796× | Rust |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 4,642 | 13,275 | 2.860× | Rust |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | 5,007 | 12,311 | 2.459× | Rust |
| 1 | 32 | POST /api/collections/bench_write/records | 8,484 | 11,934 | 1.407× | Rust |
| 2 | 32 | POST /api/collections/bench_write/records | 8,864 | 11,092 | 1.251× | Rust |
| 3 | 32 | POST /api/collections/bench_write/records | 9,197 | 12,057 | 1.311× | Rust |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | 7,722 | 11,968 | 1.550× | Rust |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | 7,282 | 11,657 | 1.601× | Rust |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | 7,897 | 12,016 | 1.522× | Rust |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | 8,400 | 1,947 | 0.232× | Go |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | 7,094 | 2,422 | 0.341× | Go |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | 8,101 | 2,530 | 0.312× | Go |

</details>

<details>
<summary>Per-round raw results</summary>

| Round | Conc. | Workload | Server | req/s | p50 ms | p95 ms | p99 ms | Errors | Elapsed ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 | GET /api/health | Go | 15,112 | 0.057 | 0.097 | 0.190 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/health | Rust | 18,556 | 0.048 | 0.067 | 0.086 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,816 | 0.199 | 0.241 | 0.283 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 2,258 | 0.370 | 0.873 | 0.980 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,829 | 0.481 | 0.959 | 1.060 | 0 (0.00%) | 1,200 |
| 1 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,396 | 0.288 | 0.321 | 0.350 | 0 (0.00%) | 1,200 |
| 1 | 1 | POST /api/collections/bench_write/records | Rust | 7,252 | 0.128 | 0.165 | 0.206 | 0 (0.00%) | 1,200 |
| 1 | 1 | POST /api/collections/bench_write/records | Go | 5,482 | 0.157 | 0.328 | 0.583 | 0 (0.00%) | 1,200 |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 3,990 | 0.212 | 0.451 | 0.802 | 0 (0.00%) | 1,200 |
| 1 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 6,937 | 0.136 | 0.176 | 0.232 | 0 (0.00%) | 1,200 |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,710 | 0.331 | 0.592 | 0.718 | 0 (0.00%) | 111 |
| 1 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,093 | 0.165 | 0.315 | 0.673 | 0 (0.00%) | 59 |
| 1 | 8 | GET /api/health | Go | 44,237 | 0.160 | 0.317 | 0.446 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/health | Rust | 44,191 | 0.168 | 0.317 | 0.446 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 12,283 | 0.623 | 0.916 | 1.138 | 0 (0.00%) | 1,200 |
| 1 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 4,796 | 1.609 | 2.539 | 2.981 | 0 (0.00%) | 1,202 |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 3,990 | 1.914 | 3.029 | 3.813 | 0 (0.00%) | 1,202 |
| 1 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 10,948 | 0.704 | 0.997 | 1.201 | 0 (0.00%) | 1,200 |
| 1 | 8 | POST /api/collections/bench_write/records | Rust | 13,650 | 0.516 | 0.756 | 2.981 | 0 (0.00%) | 1,201 |
| 1 | 8 | POST /api/collections/bench_write/records | Go | 9,440 | 0.686 | 1.843 | 3.086 | 0 (0.00%) | 1,200 |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 7,546 | 0.933 | 1.978 | 2.607 | 0 (0.00%) | 1,201 |
| 1 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 11,449 | 0.666 | 0.934 | 1.167 | 0 (0.00%) | 1,200 |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,868 | 2.492 | 4.294 | 4.746 | 0 (0.00%) | 105 |
| 1 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 10,388 | 0.657 | 1.482 | 2.088 | 0 (0.00%) | 29 |
| 1 | 32 | GET /api/health | Go | 29,468 | 0.966 | 1.877 | 2.714 | 0 (0.00%) | 1,200 |
| 1 | 32 | GET /api/health | Rust | 34,967 | 0.806 | 1.559 | 2.136 | 0 (0.00%) | 1,201 |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 19,517 | 1.395 | 3.071 | 4.882 | 0 (0.00%) | 1,201 |
| 1 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 6,074 | 4.199 | 13.200 | 20.571 | 0 (0.00%) | 1,206 |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 5,102 | 4.342 | 20.035 | 27.662 | 0 (0.00%) | 1,207 |
| 1 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 14,267 | 1.917 | 4.310 | 6.752 | 0 (0.00%) | 1,201 |
| 1 | 32 | POST /api/collections/bench_write/records | Rust | 11,934 | 2.367 | 5.839 | 7.515 | 0 (0.00%) | 1,206 |
| 1 | 32 | POST /api/collections/bench_write/records | Go | 8,484 | 2.694 | 10.595 | 16.117 | 0 (0.00%) | 1,203 |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 7,722 | 3.036 | 11.132 | 17.190 | 0 (0.00%) | 1,203 |
| 1 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 11,968 | 2.626 | 3.330 | 3.691 | 0 (0.00%) | 1,203 |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 1,947 | 15.468 | 23.823 | 24.646 | 0 (0.00%) | 154 |
| 1 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 8,400 | 2.744 | 9.644 | 13.451 | 0 (0.00%) | 36 |
| 2 | 1 | GET /api/health | Rust | 17,603 | 0.049 | 0.076 | 0.127 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/health | Go | 14,368 | 0.058 | 0.112 | 0.216 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 1,960 | 0.418 | 1.010 | 1.196 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,614 | 0.203 | 0.263 | 0.401 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,667 | 0.257 | 0.333 | 0.479 | 0 (0.00%) | 1,200 |
| 2 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,723 | 0.504 | 1.023 | 1.166 | 0 (0.00%) | 1,200 |
| 2 | 1 | POST /api/collections/bench_write/records | Go | 5,034 | 0.167 | 0.364 | 0.649 | 0 (0.00%) | 1,200 |
| 2 | 1 | POST /api/collections/bench_write/records | Rust | 6,774 | 0.133 | 0.194 | 0.329 | 0 (0.00%) | 1,200 |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 6,114 | 0.139 | 0.278 | 0.503 | 0 (0.00%) | 1,200 |
| 2 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 3,934 | 0.218 | 0.453 | 0.810 | 0 (0.00%) | 1,200 |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 4,951 | 0.173 | 0.301 | 0.697 | 0 (0.00%) | 61 |
| 2 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,546 | 0.364 | 0.582 | 0.709 | 0 (0.00%) | 118 |
| 2 | 8 | GET /api/health | Rust | 36,990 | 0.194 | 0.373 | 0.517 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET /api/health | Go | 26,822 | 0.262 | 0.547 | 0.752 | 0 (0.00%) | 1,200 |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 5,740 | 1.077 | 2.981 | 4.485 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 10,876 | 0.649 | 1.130 | 2.228 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 9,675 | 0.755 | 1.297 | 2.093 | 0 (0.00%) | 1,201 |
| 2 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 3,769 | 2.024 | 3.313 | 4.030 | 0 (0.00%) | 1,203 |
| 2 | 8 | POST /api/collections/bench_write/records | Go | 8,110 | 0.816 | 2.155 | 3.318 | 0 (0.00%) | 1,201 |
| 2 | 8 | POST /api/collections/bench_write/records | Rust | 11,355 | 0.640 | 0.905 | 2.931 | 0 (0.00%) | 1,201 |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 10,957 | 0.711 | 0.940 | 1.161 | 0 (0.00%) | 1,200 |
| 2 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 6,639 | 1.050 | 2.353 | 3.135 | 0 (0.00%) | 1,201 |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 4,866 | 1.164 | 4.214 | 9.121 | 0 (0.00%) | 62 |
| 2 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,701 | 2.601 | 5.037 | 5.904 | 0 (0.00%) | 111 |
| 2 | 32 | GET /api/health | Rust | 35,146 | 0.806 | 1.522 | 2.079 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET /api/health | Go | 27,640 | 1.029 | 2.009 | 2.718 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 6,193 | 3.945 | 13.269 | 24.327 | 0 (0.00%) | 1,204 |
| 2 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 15,147 | 1.815 | 4.251 | 6.052 | 0 (0.00%) | 1,201 |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 13,275 | 1.931 | 4.816 | 7.854 | 0 (0.00%) | 1,202 |
| 2 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 4,642 | 5.120 | 20.507 | 28.230 | 0 (0.00%) | 1,209 |
| 2 | 32 | POST /api/collections/bench_write/records | Go | 8,864 | 2.513 | 10.231 | 15.566 | 0 (0.00%) | 1,203 |
| 2 | 32 | POST /api/collections/bench_write/records | Rust | 11,092 | 2.596 | 6.103 | 7.471 | 0 (0.00%) | 1,206 |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 11,657 | 2.710 | 3.283 | 3.603 | 0 (0.00%) | 1,202 |
| 2 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 7,282 | 3.233 | 11.807 | 18.573 | 0 (0.00%) | 1,203 |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 7,094 | 3.118 | 11.826 | 15.830 | 0 (0.00%) | 42 |
| 2 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,422 | 13.181 | 16.220 | 16.577 | 0 (0.00%) | 124 |
| 3 | 1 | GET /api/health | Go | 14,170 | 0.059 | 0.113 | 0.214 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/health | Rust | 17,467 | 0.050 | 0.073 | 0.125 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | Rust | 4,499 | 0.209 | 0.275 | 0.402 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET /api/collections/bench_read/records?perPage=50 | Go | 1,869 | 0.442 | 1.071 | 1.259 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 1,581 | 0.541 | 1.109 | 1.394 | 0 (0.00%) | 1,200 |
| 3 | 1 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 3,237 | 0.299 | 0.347 | 0.427 | 0 (0.00%) | 1,200 |
| 3 | 1 | POST /api/collections/bench_write/records | Rust | 6,966 | 0.131 | 0.181 | 0.277 | 0 (0.00%) | 1,200 |
| 3 | 1 | POST /api/collections/bench_write/records | Go | 5,300 | 0.161 | 0.354 | 0.606 | 0 (0.00%) | 1,200 |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | Go | 3,974 | 0.216 | 0.462 | 0.783 | 0 (0.00%) | 1,200 |
| 3 | 1 | PATCH /api/collections/bench_update/records/{id} | Rust | 6,792 | 0.137 | 0.184 | 0.260 | 0 (0.00%) | 1,200 |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,773 | 0.335 | 0.466 | 0.762 | 0 (0.00%) | 108 |
| 3 | 1 | DELETE /api/collections/bench_write/records/{id} | Go | 5,373 | 0.167 | 0.235 | 0.474 | 0 (0.00%) | 56 |
| 3 | 8 | GET /api/health | Go | 32,475 | 0.218 | 0.453 | 0.633 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/health | Rust | 32,786 | 0.225 | 0.441 | 0.613 | 0 (0.00%) | 1,200 |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | Rust | 11,438 | 0.643 | 1.058 | 1.655 | 0 (0.00%) | 1,201 |
| 3 | 8 | GET /api/collections/bench_read/records?perPage=50 | Go | 4,040 | 1.813 | 3.277 | 4.804 | 0 (0.00%) | 1,201 |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 3,865 | 1.976 | 3.157 | 3.823 | 0 (0.00%) | 1,201 |
| 3 | 8 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 9,888 | 0.748 | 1.204 | 1.965 | 0 (0.00%) | 1,200 |
| 3 | 8 | POST /api/collections/bench_write/records | Rust | 12,233 | 0.579 | 0.908 | 2.772 | 0 (0.00%) | 1,200 |
| 3 | 8 | POST /api/collections/bench_write/records | Go | 10,405 | 0.630 | 1.670 | 2.885 | 0 (0.00%) | 1,201 |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | Go | 6,987 | 0.999 | 2.202 | 2.904 | 0 (0.00%) | 1,201 |
| 3 | 8 | PATCH /api/collections/bench_update/records/{id} | Rust | 12,171 | 0.632 | 0.869 | 1.159 | 0 (0.00%) | 1,200 |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,366 | 3.081 | 5.297 | 6.524 | 0 (0.00%) | 127 |
| 3 | 8 | DELETE /api/collections/bench_write/records/{id} | Go | 9,236 | 0.696 | 2.207 | 3.633 | 0 (0.00%) | 32 |
| 3 | 32 | GET /api/health | Go | 31,668 | 0.917 | 1.674 | 2.238 | 0 (0.00%) | 1,200 |
| 3 | 32 | GET /api/health | Rust | 31,188 | 0.916 | 1.811 | 2.436 | 0 (0.00%) | 1,200 |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | Rust | 16,490 | 1.672 | 3.836 | 5.376 | 0 (0.00%) | 1,201 |
| 3 | 32 | GET /api/collections/bench_read/records?perPage=50 | Go | 5,789 | 4.484 | 13.324 | 21.017 | 0 (0.00%) | 1,207 |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Go | 5,007 | 4.354 | 19.671 | 29.437 | 0 (0.00%) | 1,211 |
| 3 | 32 | GET .../records?perPage=50&filter=(category='alpha')&sort=-score | Rust | 12,311 | 2.055 | 5.240 | 9.790 | 0 (0.00%) | 1,202 |
| 3 | 32 | POST /api/collections/bench_write/records | Rust | 12,057 | 2.290 | 5.589 | 7.056 | 0 (0.00%) | 1,202 |
| 3 | 32 | POST /api/collections/bench_write/records | Go | 9,197 | 2.489 | 9.726 | 14.648 | 0 (0.00%) | 1,203 |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | Go | 7,897 | 2.973 | 10.809 | 16.834 | 0 (0.00%) | 1,203 |
| 3 | 32 | PATCH /api/collections/bench_update/records/{id} | Rust | 12,016 | 2.561 | 3.330 | 3.845 | 0 (0.00%) | 1,201 |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | Rust | 2,530 | 11.247 | 18.514 | 20.045 | 0 (0.00%) | 119 |
| 3 | 32 | DELETE /api/collections/bench_write/records/{id} | Go | 8,101 | 2.773 | 11.173 | 13.356 | 0 (0.00%) | 37 |

</details>

## Data directories

| Round | Go data dir (after seed → final) | Rust data dir (after seed → final) |
| --- | --- | --- |
| 1 | Go: 5.42 MiB → 107.38 MiB | Rust: 5.45 MiB → 128.88 MiB |
| 2 | Go: 5.42 MiB → 94.25 MiB | Rust: 5.45 MiB → 122.71 MiB |
| 3 | Go: 5.42 MiB → 102.20 MiB | Rust: 5.45 MiB → 121.34 MiB |

## Caveats

- Loopback HTTP only: no TLS, no reverse proxy, no network latency. Results measure server + local SQLite work, plus the Node.js client.
- Both servers run with their default request logging/settings. The harness does not tune either one.
- The Node.js client is a single process; at high concurrency it can become the bottleneck and compress differences.
- Rounds run sequentially on one machine, so thermal/frequency drift and background load remain possible. Alternating order and reporting spread mitigate, but do not eliminate, that bias.
- Percentiles are nearest-rank over the requests completed in the measured window; delete cells are fixed-count and therefore shorter at low latency.
- The collections intentionally omit `created`/`updated` autodate fields (PocketBase rejects `sort=-created` without them); sorting uses the numeric `score` field.
- Use at least three rounds before drawing conclusions. This file reports medians and spread rather than a single-run winner.

