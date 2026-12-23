# P106-090 (GP106) — отчёт по шагам V0–V3 и остатку до M1

| Поле | Значение |
|---|---|
| Версия отчёта | **v1.1** |
| Дата | **2026-12-24 00:55 CET (2026-12-23 23:55 UTC)** |
| Ветка / коммит | **`v3/gp106-gr` @ `8db5c93c`** (`wt-v3-gr`) |
| Целевая карта | **P106-090** (`10de:1c09`, GP106), `0000:04:00.0`, VBIOS `86.06.5B.00.0A` |
| Стенд | CachyOS, Linux `7.3.9-1-cachyos`, i5-11400, 16 GB RAM, 3× P106-090 |
| Stock для A/B | NVIDIA **`580.196.11`** |
| Рабочие артефакты | `hw-v0-stock-*`, `hw-v1-stock-root-*`, `hw-v2-int-*`, `hw-v3-gr-*`, `hw-ab-20261224/` |

## 1. Краткий итог

- **V0/V1:** снят stock-baseline (non-root и root) по 3× P106-090.
- **V2:** интеграция `sa/cuda` + `sa/core` + `sa/pcie`: подтверждены **PCIe Gen2 (#1930)** и **power1_average (#1760)**; CUDA падал (`cuCtxCreate 719/999`, Xid 32 PBDMA) из-за отсутствия GP106 GR/CUDA-стека.
- **V3:** в `wt-v3-gr` перенесён Pascal GP107/GP106 signed-runtime (`p106/gp106-on-master`) и исправлены Gen2/boost/telemetry. На чистом буте P106-090 **CUDA заработал**: требуемые parity-проверки PASS, Gen2 `5.0 GT/s x4`, Boost3/P0, hwmon полный, teardown чистый.
- **Статус M1:** строка `Pascal Mining` **не доведена до 100%**. Работа подтверждена на ветке и только на P106-090; не влита в `upstream/master`, остаются VRAM-дельта, FMA/ idle power, recovery, Graphics (Vulkan/EGL), A/B cold-init/llama.cpp, подтверждение P102/P104/P106-100 и формальная приёмка `validate_all`.

## 2. Шаги V0–V3

### V0 — stock baseline (non-root)

- Артефакты: `hw-v0-stock-20261223T212122Z/`.
- Сняты `lspci`, `lspci -vvnn` + `-Dnn`, `nvidia-smi -L/-q/-x`, `nvidia-smi-query.csv`, parity по 3 картам.
- 3× P106-090 (`01:00.0`, `02:00.0`, `04:00.0`), CC 6.1; реальные атрибуты: `clock_rate=1531000`, `memory_clock_rate=4004000`, `global_memory_bus_width=192`, `l2_cache_size=1572864`, `multiprocessor_count=5`.
- Parity stock: `parsed_passed=false` только из-за отсутствующих optional CUDA libs; все required-поля доступны.
- PCIe всех трёх карт: `2.5 GT/s x4` под stock.

### V1 — stock root baseline

- Артефакты: `hw-v1-stock-root-20261223T212204Z/` (пустой первый запуск `...212159Z` не использовался).
- Снято под root: `dmesg`, полный `lspci -vv`, `/proc/interrupts`, `/proc/driver/nvidia/*`, sysfs-link, `tainted`.
- `tainted=12289`; link всех 3 карт `2.5 GT/s x4`.
- Назначение: опорный снимок состояния стока для сравнения с V2/V3.

### V2 — интеграция `sa/cuda-20261223` + `sa/core-20261223` + `sa/pcie-20261223`

- Ветка/дерево: `v2/int-20261223`, `wt-v2-int`; runner `v2.sh` / `v2-run.sh`.
- Прогоны `hw-v2-int-*`:
  - **#1 (`21:40:49Z`)**: probe PASS, **#1930 Gen2 PASS** (`cap2_slsv 2→6`, `tls 1→2`, `5.0 GT/s x4`, после teardown обратно `2.5 GT/s x4`), teardown чистый; **CUDA FAIL** `cuCtxCreate_v2 719/999`, Xid 32 PBDMA, `power1_average` пуст.
  - **#2 (`21:48:40Z`)**: остановлен на `health-pre` из-за держателей `/dev/nvidia*`; в `v2.sh` добавлены ожидание/`fuser -k`.
  - **#3 (`21:55:49Z`)**: после установки `/lib/firmware/nvidia-rs/580.178.04/gp104-runtime.fw` — **#1760 PASS**: `power1_average=10.142 W`, P8 `607/405 MHz`, `30 °C`, notes `50490001=0x01`, `4c470024=0x02400000`; **#1930 PASS**; CUDA bench/parity — timeout `124`.
- Диагноз: в V2 нет GP106 GR/CUDA-стека (отсутствовали коммиты `161cb8704`, `f4d6cd823`, `58794dd07` и др. из `fbaf8663`/`p106/gp106-on-master`).

### V3 — signed GP107/Pascal GR/CUDA runtime

- Ветка `v3/gp106-gr` (`wt-v3-gr`), исходная точка `v2/int-20261223`.
- Ключевые коммиты:
  - `b2f9c649`: `gp106_gr_init` (GP106 PGRAPH setup);
  - `aa7c7f4c`: merge `p106/gp106-on-master` + V2-стек (GP107/Pascal GR/CUDA runtime, golden context, FECS/GPCCS, signed PMU);
  - `4563e6bd`: Gen2 внутри signed-runtime, `gp10x_boost3=1`, `supports_gp107_cuda_boost`, PMGR power telemetry;
  - `12f5756e`: делегирование `supports_gp107_cuda_boost` через `LiveEnginePool`;
  - `e55907ec`: устранён двойной node-lock в `park_legacy_runtime` (hwmon `pstate/mem_clock/temp`);
  - `8db5c93c`: `docs/p106-090-notes.md` + A/B-отчёт.
- Прогоны V3:
  - `hw-v3-gr-20261223T230836Z`: первый рабочий CUDA (`context_created=true`), parity required PASS, teardown чистый; но boost не поднялся (`D2D 6.853`, `memset 11.857`, `FMA 0.652`), Gen2 не применялся, power пуст.
  - `hw-v3-gr-boot-20261223T232334Z`: Gen2 PASS, `power1_average=12.965 W`, но boost ещё не дошёл до engine (pool-default `supports_gp107_cuda_boost=false`).
  - `hw-v3-gr-boot-20261223T233208Z`: после `12f5756e` — Boost3/P0 `1873 MHz`, `D2D 79.308`, `memset 156.085`, `FMA 1.842`, `power=37.007 W`; hwmon `pstate/mem/temp` ещё пусты.
  - `hw-v3-gr-boot-20261223T234048Z`: после `e55907ec` — hwmon заполнен: `pstate=P0`, `gpc=1873`, `mem=4006`, `power=37.007 W`, `temp=33 °C`, `in0=1062 mV`.
  - **`hw-v3-gr-boot-20261223T234531Z` (финальный, с idle-снимком)**: `open_rc=0`, `probe_rc=0`, `bench_rc=0`, `rmmod_rc=0`, health-post OK.

## 3. Финальные проверенные результаты V3

### 3.1 Прогон `hw-v3-gr-boot-20261223T234531Z`

- Загрузка: `pci_target=0000:04:00.0 driver_version=580.196.11 runtime_engines=1 pcie_gen2_unlock=1 gp10x_boost3=1`.
- **CUDA:** `context_created=true`, `context_destroyed=true`, `passed=true`; `D2D 79.240 GB/s` (`79.021/79.240/79.286`), `memset 156.146 GB/s` (`155.974/156.146/156.152`), `FMA 1.842 TFLOP/s` (`1.738/1.842/1.920`).
- **Parity:** все required `true`, `parity_req_false=[]`; дайджесты совпали со stock V0: `fp64_3d_digest=0xd2c288f6f678df96`, `multistream_digest=0x18c9d885`, `graph/coop/capture/vmm_digest=0x3c903805`, `shmem_atomic_total=2719744`. `passed=false` только из-за отсутствующих optional libs (`cublas/cufft/curand/cublaslt/cufft2d/nvrtc/cusparse/cusolver`).
- **PCIe Gen2:** после open/bench/parity `5.0 GT/s x4` (`cap2_slsv=6`, `tls=2`); после teardown `2.5 GT/s x4`; stock восстановлен.
- **hwmon idle (5 с после open):** `pstate=P8`, `gpc=607 MHz`, `mem=405 MHz`, `power1_average=9.955 W`, `temp=29 °C`, `in0=687 mV`.
- **hwmon load:** `pstate=P0`, `gpc=1860 MHz`, `mem=4006 MHz`, `power1_average=37.104 W`, `power1_cap=75 W`, `temp=35 °C`, `in0=1050 mV`.
- **Ошибки:** Xid/PBDMA отсутствуют; teardown `rmmod nvidia_rs rc=0`; stock-модули и 3 GPU восстановлены.

### 3.2 Парный stock `580.196.11` (тот же бут)

Артефакт: `hw-ab-20261224/stock-bench-234531.log`.

| Метрика | Stock `580.196.11` | V3 `nvidia_rs` | Delta |
|---|---:|---:|---:|
| Idle | P8, 139/405 MHz, **6.10 W**, 30 °C | P8, 607/405 MHz, **9.955 W**, 29 °C, 687 mV | **+3.855 W (+63%)** |
| D2D (256 MiB) | 77.291 GB/s (77.291/76.646/79.298) | **79.240 GB/s** (79.021/79.240/79.286) | **+2.5%** |
| memset (256 MiB) | 156.128 GB/s (157.814/155.685/156.128) | 156.146 GB/s (155.974/156.146/156.152) | +0.01% |
| FP32 FMA | **2.020 TFLOP/s** (2.020/2.020/2.011) | 1.842 TFLOP/s (1.738/1.842/1.920) | **−8.8%** |
| Load clocks | P0, 1873/4006 MHz; 32.19 W сразу после bench, 5 с спустя 797 MHz/22.84 W | P0, 1860/4006 MHz, **37.104 W**, 1050 mV, 35 °C | clocks ~паритет; power выше |
| PCIe link | 2.5 GT/s x4 | **5.0 GT/s x4** | Gen2 активен |
| `total_mem` / bench VRAM | 6,362,824,704 B / 6068 MiB | 5,905,580,032 B / 5632 MiB | **−436 MiB** |

Оговорки к методике:
- stock load power — мгновенный `nvidia-smi` сразу после bench, не синхронная 1 Hz трасса; stock ещё остаётся P0 ~5 с после процесса;
- idle V3 снят через 5 с после open; stock — после полного остывания/сброса в P8 (~1.5 мин); поэтому idle-сравнение приблизительное по времени;
- D2D stock имеет заметный разброс между сессиями (в другом прогоне 79.059 GB/s); трактовать D2D как «на уровне stock», а не устойчивый +2.5%.

## 4. Методика работы: субагенты и пайплайн

### 4.1 Субагенты (делегирование)

Тяжёлые offline-задачи разбивались на изолированные фоновые `delegate_task`-ветки; родитель (этот агент) оставлял за собой интеграцию, сборку, железо, root/askpass, ребуты и финальную проверку результатов детей по артефактам, а не по их summary.

| Delegation | Задачи | Что дало |
|---|---|---|
| `deleg_5aa69032` (2) | Ребейз PR #332 на `upstream/master` → ветка `p106/332-rebase-master`; merge `upstream/master` в `p106/gp106-on-1483` → ветка `p106/gp106-on-master`, сборка/коммиты/пуш | `p106/332-rebase-master` (ветка A) проверена и отклонена по HW (`cuCtxCreate 999`); `p106/gp106-on-master` стал базой для GP107/Pascal GR/CUDA-стека, который затем вошёл в V3 |
| `deleg_cc8e09d2` (4) | CUDA: разобрать/подготовить #1607 + #1611 на свежий master и список нужных HW-данных; Core: offline-проработка #1760 (INA3221/PMGR I2C через PMU) и оценка #631; PCIe: ребейз/ревью-фиксы #1930 и оценка #2072; Graphics: аудит GP106 GR по рецепту GP100 (#2385/#2362/#2363/#2277) и план первого патча | Параллельно закрыты offline-исследования по четырём подсистемам; результаты использованы как вход для V2/V3 и списка следующих работ. Итоговые патчи/решения родитель перепроверял сборкой и тестами |
| `deleg_07077b54` (1) | Спланировать HW-тесты для 3× P106-090 (разные тесты на картах) → `HW-TEST-PLAN-3CARDS.md` | Готовый план многокарточных HW-прогонов (`HW-TEST-PLAN-3CARDS.md`) |

Правила делегирования:
- субагенты не трогают железо, `/dev/nvidia*`, root/askpass, `insmod/rmmod` и ребут — это только зона родителя;
- каждая ветка работает в своём worktree/ветке; перед стартом — синхронизация с `upstream/master`;
- результат субагента не считается истиной, пока родитель не проверит `git log`, сборку, unit-тесты и HW-артефакты.

### 4.2 Offline-first: сначала без ребутов

Изначально работали по правилу «без паролей и ребутов, максимум offline»:
- все merge/rebase/конфликты, правки Rust/C, `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo test --workspace`, `sh tools/test_kernel_unit.sh`, `make modules` и `tools/check_kernel_module.py` выполнялись до любого касания железа;
- сложные интеграции (V2 merge, V3 merge `p106/gp106-on-master`, конфликты `adapter_start.rs`/`rmapi_engine.rs`/`channel.rs`) разбирались в worktree без загрузки модуля;
- если ошибка ловилась статически/юнит-тестами, правили без ребута.

Но на P106-090 выяснилось: **достоверен только первый прогон после ребута**; после boost-прогона следующий без ребута ломается (`999`/teardown `−5`), а `GP107 retirement failed, reboot required` оставляет модуль залипшим до ребута. Поэтому перешли от «много мелких HW-попыток» к **накоплению offline-кандидата и одному комплексному прогону на чистый boot**.

### 4.3 Один чистый boot = полный HW-тест

`v3.sh` / `p106-v3-boot.service` выполняет за один заход:
1. остановка держателей (`display-manager`, `strata`, `hermes-gateway`), ожидание освобождения `/dev/nvidia*` и `/dev/dri/*`;
2. `health-pre` gate (taint/safe);
3. выгрузка stock-модулей, `insmod nvidia_rs` с `pci_target=0000:04:00.0 driver_version=580.196.11 runtime_engines=1 pcie_gen2_unlock=1 gp10x_boost3=1`;
4. first-open, `nv-rs-rmapi-probe`;
5. снимок `hwmon-idle` (5 с без CUDA-клиента);
6. CUDA bench (`p106_cuda_bench.py --runs 3 --json`), `hwmon` load;
7. parity suite;
8. снимки PCIe link до/после open/bench/teardown (`cap2_slsv`, `tls`, speed);
9. `rmmod nvidia_rs`, восстановление stock, `health-post`, возврат display-manager и hermes-gateway;
10. `v2-summary.json`, `run.log`, `dmesg-*`, `notes.txt`, `link.txt`, `hwmon*.txt`, `bench.log`, `parity.log`.

Автоматизация ребута:
- флаг `.v3-pending` + systemd unit `p106-v3-boot.service` (`WantedBy=multi-user.target`, `After=display-manager.service network-online.target`) — после ребута тест стартует сам и восстанавливает сервисы;
- таймер ребута ставится root-уровня через `systemd-run --on-active=20s --unit=p106-v3-reboot-* /bin/systemctl reboot` (user-level timer один раз упал с `status=1`, поэтому используется system-level);
- пароль/sudo — только через `SUDO_ASKPASS=/home/user/.hermes/profiles/p106/cache/scratch/askpass.sh` и `sudo -A -k -p ''`;
- после boot-прогона сервис `p106-v3-boot.service` остаётся `inactive` (oneshot), флаг удаляется, повторный запуск без нового `.v3-pending` не происходит.

### 4.4 Контроль качества и доказательность

- Любой вывод в отчёте/чате подтверждается файлом в `hw-*` или `docs/`; сырые `bench.log`, `parity.log`, `notes.txt`, `dmesg-*` сохраняются.
- Сравнение с stock — **в том же boot после teardown V3**, одинаковый `p106_cuda_bench.py`, одинаковый `--bdf`, те же 3 прогона; фиксируются samples, а не только median.
- До 100% матрица не обновляется: сначала silicon-подтверждение, затем field-report/доки/PR; оговорки (`−436 MiB`, FMA/idle, optional libs, отсутствие KVM) остаются в отчёте явно.
- После каждого изменения — сборка/тесты; после HW-прогона — чтение `v2-summary.json`, `notes.txt`, `hwmon*.txt`, `link.txt` и dmesg перед следующим шагом.

### 4.5 Как продолжаем дальше

Следующие итерации ведём тем же контуром:
1. параллельные offline-ветки (при необходимости — субагенты на отдельные подсистемы) в своих worktree от свежего `upstream/master`;
2. только offline: конфликты, код, `cargo fmt/check/test`, `test_kernel_unit.sh`, `make modules`, `check_kernel_module.py`;
3. один сборный кандидат → `.v3-pending` → чистый boot → полный HW-suite (probe + bench + idle/load hwmon + parity + PCIe link + teardown/restore);
4. разбор артефактов и A/B в том же boot; исправления вносятся offline, следующий HW-прогон — снова только после ребута;
5. PR/доки/матрица обновляются только после подтверждения на кремнии.

## 5. Что осталось сделать до M1 100%

### P0 — перенести V3 в upstream и закрыть CUDA/M1-паритет

- [ ] **Влить V3-стек в `upstream/master` / оформить PR-стек:** #1607 + #1611 + перенос GP107/Pascal GR/CUDA-runtime (`p106/gp106-on-master`) + коммиты `4563e6bd`, `12f5756e`, `e55907ec`; сейчас всё работает только в ветке `v3/gp106-gr`.
- [ ] **Повторить финальный P106-090 прогон на чистом `upstream/master`** после мержа, с field-report и ссылками на артефакты.
- [ ] **#631 / VRAM:** закрыть `total_mem`/capacity-дельту `5632` vs `6068 MiB` (`−436 MiB`); проверить формат `total_mem` в `cudaDeviceProp` и parity-наборе.
- [ ] **Полный CUDA+UVM parity против stock:** подтвердить `L2 eviction`, `TLB PRI_FIFO_EMPTY` (#611), приложить stock-дайджесты; решить вопрос optional CUDA libs (`cublas/cufft/curand/cublaslt/nvrtc/cusparse/cusolver`) — установить или зафиксировать как optional.
- [ ] **#1754:** `cuda_rc_recovery_parity` без timeout/watchdog; повторный запуск после fault, `rmmod` без ребута.
- [ ] **#2037:** MMU-fault/RC recovery на процесс; fault одного процесса не должен вешать карту, Xid 31 как у stock.

### P1 — Core 75 → 100 (P106-090 и остальные карты строки)

- [ ] **#1930 Gen2:** подтверждено на V3; довести открытый PR/ревью и влить.
- [ ] **#1760 / PMU I2C:** `power1_average` работает; закрепить upstream-PR/CI и проверить, что путь не конфликтует с signed PMU Boost3.
- [ ] **#2191 + #2192:** GP106 MCLK P8↔P0 sequence tables и MCLK clock-latch oracle — не интегрированы в V3.
- [ ] **#2072:** Pascal/Maxwell PCIe Gen3 retrain — не делали; нужна Gen3-карта для silicon.
- [ ] **Boost-стабильность:** серия ≥6 подъёмов P0 без ребута; проверить PMU SEQ timeout на 5-м подъёме; параметры прошивок `gp10x.fw`/`gp107-acr.fw`/`gp107-pmu.fw` (`/lib/firmware/nvidia-rs/580.178.04`) зафиксировать.
- [ ] **Повторяемый teardown/unload:** 10/10 `rmmod/insmod` без quarantine, без `GP107 retirement failed, reboot required`, без taint.
- [ ] **Регрессии A/B:** idle `9.955 W` / P8 `607 MHz` против stock `6.10 W` / `139 MHz` (+3.855 W); FMA `−8.8%`; устранить или документировать причину.
- [ ] **#1383:** информационные RM-контролы должны читать чип/VBIOS, а не GV100-моки.
- [ ] **#488:** cold-POST для Pascal/GP106 (сейчас только GV100).
- [ ] **Остальные карты строки:** P102-100 (GP102), P104-100 (GP104), P106-100 (GP106) — на стенде только 3× P106-090; без их silicon-подтверждения строка остаётся partial.

### P2 — Graphics 25 → 100

- [ ] Оформить GP106 GR/ACR/FECS/GPCCS как Graphics-путь отдельно от CUDA-проверки (по рецепту #2385/#2362/#2363/#2277).
- [ ] Проверить GR init + golden context + context/channel + CE на P106-090 (сейчас GR/golden/CE работают опосредованно через CUDA).
- [ ] Offscreen Vulkan: `vkCreateDevice`, `VkGraphicsPipeline`, `vkcube`.
- [ ] EGL/GLES через PRIME render offload с головным i915.
- [ ] Повторить графический набор на P106-100/P102-100/P104-100.
- [ ] Перевести ячейку Graphics в `GPU_SUPPORT_MATRIX.md` в 100% (сейчас не сделано).

### P3 — vs. Proprietary, field-report и приёмка M1

- [ ] Дозамерить парно: **cold-init** (`cuInit`/`nvidia-smi` latency), **`llama.cpp` tok/s** (нужны CUDA `llama.cpp` и фиксированная модель/квантизация), при желании — стабильную load-power трассу; обновить `docs/p106-090-notes.md`.
- [ ] Заполнить ячейку `vs. Proprietary` в `docs/GPU_SUPPORT_MATRIX.md`.
- [ ] `docs/FIELD-REPORT-p106-090.md` + подтверждение P106-100/P102-100/P104-100 (отдельные или единый отчёт с секциями).
- [ ] Обновить `docs/PARITY_AND_UNLOCKS.md` (снять Pascal-caveats после закрытия).
- [ ] `tools/validate_all.sh` на чистом дереве — PASS; на этом хосте нет `/dev/kvm` (4 guest-шага ранее FAIL), нужен KVM-хост/CI или явная фиксация SKIP в релизной записи.
- [ ] Закрыть/объяснить все открытые pre-GSP issues (`#1593/#1616/#631/#1754/#2037/#2191/#2192/#2072/#1383/#488/#611` и др.) по правилу M1.
- [ ] Обновить матрицу: `Pascal Mining` — Core/CUDA/Graphics = 100, Display `n/a`, vs. Proprietary заполнено; ни одной `partial`.

## 6. Критерий готовности M1 (напоминание)

100% = verified on silicon для **всех** карт строки (`P102-100`, `P104-100`, `P106-100`, `P106-090`):
- field-report по каждой карте с `nvidia-smi` + CUDA round-trip и parity-дайджестами против stock;
- `tools/validate_all.sh` PASS (допустимые SKIP только оговорённые, с фиксацией причин);
- Core/CUDA/Graphics 100% в матрице, Display `n/a`, vs. Proprietary заполнено;
- ни одной `partial` ячейки; все pre-GSP issues закрыты фиксом или stock-equivalent объяснением.

## 7. Быстрая шпаргалка по воспроизведению

```bash
# V3 boot runner (root-обвязка остановки держателей, insmod, CUDA bench, parity, teardown)
cd /home/user/p106_nvdriver
TREE=/home/user/p106_nvdriver/wt-v3-gr BDF=0000:04:00.0 bash v3.sh
# или автозапуск после ребута: systemd unit p106-v3-boot.service + флаг .v3-pending
```

Ключевые параметры модуля: `pci_target=0000:04:00.0 driver_version=580.196.11 runtime_engines=1 pcie_gen2_unlock=1 gp10x_boost3=1`.

Ключевые артефакты:

- `hw-v3-gr-boot-20261223T234531Z/` — финальный V3-прогон и A/B;
- `hw-ab-20261224/stock-bench-234531.log` — парный stock-прогон;
- `docs/p106-090-notes.md` — field notes V3 vs stock;
- `hw-v0-stock-20261223T212122Z/`, `hw-v1-stock-root-20261223T212204Z/`, `hw-v2-int-*` — история V0–V2.
