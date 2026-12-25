# lua514rs 性能说明

本文记录 `lua514rs` 当前交付版本的基准结果、测量方法、输出校验、火焰图热点和历史优化里程碑。原始同轮数据见 [`../bench/results/same_run.json`](../bench/results/same_run.json)，完整 LuaJIT 生态对比与优化记录见 [`LUAJIT_ARENA_REPORT.md`](LUAJIT_ARENA_REPORT.md) 第 7、8 节。

## 1. 测量方法

当前六项官方基准结果来自**同一轮** `lua514rs` 与官方 LuaJIT 的受控对比：

- **严格串行**：一次只运行一个基准进程，不并行执行其他基准或后台任务。
- **独立进程 + 高精度计时**：使用 Node `spawnSync` 启动独立进程，以 `process.hrtime.bigint()` 包裹进程执行并换算为毫秒（计时包含进程启动/退出开销）。
- **交替顺序**：同一基准的 `lua514rs` 与官方 LuaJIT 交替启动，降低连续运行同一实现带来的频率/缓存状态偏置。
- **3 轮取最小值**：每个基准在同一轮中运行 3 轮，取最小耗时作为该项成绩，再对 6 项求和并计算相对官方 LuaJIT 的逐项比值与几何平均。
- **输出严格校验**：每次运行的 stdout 必须与预期字符串完全一致（去除首尾空白后比较），否则该次运行不计入有效结果。
- **宿主机环境**（arena 报告记录的测试环境）：Debian 12，2 核 Intel Celeron 3965U，8 GB RAM。
- **噪声说明**：同一实现多次运行的波动约 ±1–3%，单项差异在约 ±5% 内应视为同档；尤其 `nsieve`、`mandelbrot`、`spectral-norm` 与官方差距已接近测量噪声，不应解读为稳定大幅领先。不同机器、不同负载或不同轮次的数据不应直接混排比较。

## 2. 六项官方基准结果

下表为 `bench/results/same_run.json` 中当前已交付的同轮串行结果（3 轮最小值，单位 ms）：

| 基准 | 规模（默认参数） | lua514rs (ms) | 官方 LuaJIT (ms) | 比值 (rs/lj) | 预期输出（已校验） |
|---|---:|---:|---:|---:|---|
| spectral-norm | N=1200 | 171.7 | 175.2 | 0.98x | `0.361967397` |
| n-body | N=400000 | 116.6 | 132.1 | 0.88x | `-0.169075164 -0.169092782` |
| mandelbrot | N=1200 | 211.8 | 213.7 | 0.99x | `571628` |
| fannkuch-redux | n=10 | 773.0 | 830.1 | 0.93x | `38 73196` |
| binary-trees | N=13 | 457.1 | 471.0 | 0.97x | `32767 163830` |
| nsieve | N=7 | 150.3 | 150.6 | 1.00x（约 0.998x） | `98610` |
| **合计** | — | **1880.5** | **1972.7** | **0.95x（几何平均 0.958x）** | — |

结论：当前同轮总耗时 `1880.5 ms`，相对同轮官方 LuaJIT `1972.7 ms` 约 **0.95x**，6 项比值的几何平均为 **0.958x**。六项输出均与官方 LuaJIT 及 NOJIT 解释器一致。

### 输出校验

- `spectral-norm.lua`：打印 `string.format("%.9f", ...)`，预期 `0.361967397`。
- `n-body.lua`：打印初始/结束能量，预期 `-0.169075164 -0.169092782`。
- `mandelbrot.lua`：打印落入集合的像素数，预期 `571628`。
- `fannkuch-redux.lua`：打印最大翻转次数与校验和，预期 `38 73196`。
- `binary-trees.lua`：打印校验值，预期 `32767 163830`。
- `nsieve.lua`：打印素数计数，预期 `98610`。

## 3. 火焰图说明与热点摘要

`bench/flamegraphs/` 保存 2026-12-24 采集的 perf 火焰图快照（6 项单项 + 合并图，含 `.folded`/`.svg`/`.png`）。采集环境为 Debian 12、`perf 6.1.195`，使用 `perf record -e cycles:u -F 999 --call-graph dwarf,16384`，并通过 `LUA514RS_PERFMAP=1` 将 JIT/leaf 符号写入 `/tmp/perf-<pid>.map`，使 JIT 帧可被 perf/flamegraph 解析。原始 `perf.data` 未保留；复现命令见 [`../bench/flamegraphs/README.md`](../bench/flamegraphs/README.md)。

> 注意：这些火焰图是历史快照，**尚未按最终第十轮二进制重新采集**。快照热点用于解释早期优化方向；当前版本的性能以第 2 节同轮数据和 `LUAJIT_ARENA_REPORT.md` 第 7/8 节为准。

历史快照中的主要热点（来自 `bench/flamegraphs/README.md` 与 `LUAJIT_ARENA_REPORT.md` 第 8 节）：

- **spectral-norm**：全部时间在 JIT；`lua514rs_jit_L9_p3_c33`（Atv）约 41.2%，`lua514rs_jit_L2_p3_c33`（Av）约 39.9%，`lua514rs_leaf_L1_p2_c16`（A 数值叶）约 18.8%（优化前 24.7%）。
- **n-body**：`advance`（`L20_p3_c129`）占 99.0% 路径，几乎 100% JIT；内联 `math.sqrt` 后原约 9.9% 的 C 调用链降至约 0.2%。
- **fannkuch-redux**：100% 在单个 JIT 函数 `fannkuch`（`L1_p1_c179`）。
- **mandelbrot**：99.7% 在主 chunk JIT（`L0_p0_c113`）；未定型算术缓存化后总 cycles 从约 2.11e9 降到约 1.40e9。
- **nsieve**：`nsieve` JIT 占 99.8%；`jit_get_table_raw` 约 4.2%，表写 helper 已被常量键/append 快路径消除。
- **binary-trees**：GC/分配主导；`collect_garbage_inner` 路径约 50.9%，libc `malloc/free` 等约 30.7%，`jit_new_table` 路径约 55.7%，`jit_call` 约 16.7%（递归函数含 deopt guard 时为非 clean，经 helper 进入），显式 `collectgarbage("collect")` 约 16.6%。
- **第十轮后的变化**：`binary-trees` 的 GC 热点已迁移为稠密 bitmap 标记（约 47 ms，标记只读对象首 cacheline）和只扫死亡位、不触碰存活对象的 sweep（约 7.4 ms）；非 GC 部分以 JIT 递归/数组访问与内联表分配为主。该变化未体现在旧火焰图快照中。

## 4. 密集微基准列表与用途

`bench/` 还包含一组用于跟踪调用/算术路径的密集微基准。它们不替代 6 项官方基准，主要用于观察 JIT 调用、返回值、数值缓存与内联优化的变化：

| 脚本 | 内容 | 主要用途 | 当前记录输出 |
|---|---|---|---|
| `microA.lua` | 5M 次 `s = s + A(i, i)`，`A` 为纯算术小函数 | 观察纯数值函数调用+内联/返回值路径 | `0.44065941997755` |
| `microB.lua` | 5M 次 `s = s + B(i, i)`，`B(i,j) = i+j` | 观察简单函数调用返回与累加路径 | `25000005000000` |
| `microC.lua` | 5M 次内联算术循环（无函数调用） | 观察纯算术循环的 XMM 缓存/类型优化 | `0.44065941997755` |
| `microD.lua` | 5M 次 `s = s + i` | 观察最简数值 for 循环开销 | `12500002500000` |
| `microE.lua` | 5M 次 `x = B(i, i)`（不累加） | 观察调用返回值写入/覆盖路径 | `10000000` |
| `callbench.lua` | 10M 次 `s = f(i)`，`f(x) = x+1` | 观察高频小函数调用路径 | `10000001` |

`bench/results/same_run.json` 中同时保留了这些微基准在某一轮的同轮历史耗时（包括当时仍明显慢于官方 LuaJIT 的调用密集项）。**当前源码仍在持续优化密集微基准/调用路径，这些历史数据不应作为最终结论**；需要最新结果时应在目标机器上按第 1 节方法重新串行测量。

## 5. 历史优化里程碑摘要

以下里程碑来自 [`LUAJIT_ARENA_REPORT.md`](LUAJIT_ARENA_REPORT.md) 第 7 节（按报告记录整理，未重新测量）：

- **2026-12-23 首版基线**：六项总计约 **9042.6 ms / 4.47x**（相对官方 LuaJIT）。
- **第 1–2 轮**：字段站点哈希槽缓存；`Ty::Int` 与比较分支融合；编译器左值合并；纯数值叶内联 v2；循环携带 XMM phis 与循环不变量；条件表指针 guard 缓存（R10/RSI）；多轮循环分析与表操作特化。
- **第 3 轮**：数值 for 索引钉位 `pin_int`；不变表数组指针提升 `inv_arr`；RAX 持有上次 Get 结果、待定字段折叠等微优化。
- **第 4 轮**：通用循环整型 phi 钉位 `int_pins`；键哈希语义与解释器对齐（大数 double/±0.0）；新增 `adv_gpr`、`adv_bigkey`、`adv_52`、`adv1–3`、`steptest` 等回归用例。
- **第 5 轮**：跨条件分支常量键表读 CSE（`rk_cse`）；`branch_sources`/`skipped_pcs` 保持融合链入口状态；运行时 CSE 守卫防 `__index` 副作用被绕过。
- **第 6 轮**：循环头钉位 guard 合并（原始位型 `|x|<2^52` 同时拒绝 NaN/Inf/标签值）；fannkuch 1605.5 → 1563.2 ms。
- **第 7 轮**：修复 `t[k] = nil` 后 `__index` 失效（`hash_set` 对 nil 值改为删除 key，新增 `adv_nilmeta`/`adv_rkcse`）；循环入口 32 字节对齐；fannkuch 1563.2 → 1542.5 ms，总计 3063.2 ms / 1.53x。
- **第 8 轮**：mandelbrot 冷路径/退出快照优化（`CmpCold`、`inv_regs`、`phi_exit_targets`）；Table 增加 `zero_val` 与紧凑布局；`hoist_tbl`/`hoist_arr` 循环表与数组提升；延迟冷路径拆分（`HoistGetCold`/`HoistSetCold`）；数值 for 双表数组提升 `for_arr`；fannkuch 1542.5 → 1096.0 ms；该轮总计 2596.0 ms / 1.31x（几何平均 1.280x）。
- **第 9–10 轮（2026-12-25 最终版）**：
  - spectral-norm：参数绑定、`pending_arr` 内存索引折叠、局部纯数值叶调用与寄存器复用，305.9 → 171.7 ms；
  - mandelbrot：while 循环旋转、`movaps`、乘 2.0 改写 `addsd`、`direct_phi`/复数平方 phi 折叠、`fast_hdr_entry`、`exitopt`；
  - n-body：新 NaN-boxing 方案（所有原始 NaN 均表示普通数值，删除 JIT NaN 规范化存储）、`direct_stack`、`inv_xmm`、`pending` 字段折叠，最终 116.6 ms；
  - nsieve：`fused_set_const`、`int_for_var_step`、`fused_test_after_get`、`NestedForInt`，200.7 → 150.3 ms；
  - fannkuch-redux：交换对融合、`CopyCold`、`preheader_const_int`/`hconst`、`roundsd_trunc`、`shift_arr`、`swap_no_bounds`/`swap_high_gpr`/`int_pin_no_double`/`DeoptFlushPins`、`pre_cancel`、`zero_cmp` 等，1096.0 → 773.0 ms；
  - binary-trees：GC/表对象全面重构——稠密 bitmap 标记、稳定槽位数组 + 空闲槽复用、与槽位并行的稠密 `gc_kinds`、只扫死亡位且不触碰存活对象的 sweep、死亡表进入 `table_pool`、`Table` 固定 128 字节布局与内联 2 数组元素、`zero_val`、`PoolAlloc` 约 64 KB 块逆序分发等，630.1 → 457.1 ms；
  - 最终同轮结果：总计 **1880.5 ms / 0.95x（几何平均 0.958x）**，相比 2026-12-23 首版基线累计约 **4.81x** 加速。

历史性能数据与逐轮细节（含当时官方 LuaJIT 对照值和各项比值）见 [`LUAJIT_ARENA_REPORT.md`](LUAJIT_ARENA_REPORT.md) 第 7 节；基准脚本运行方式见 [`../bench/README.md`](../bench/README.md)。
