# LuaJIT 家族抓取与串行性能对比报告

> 本文件为 LuaJIT 生态基准与一致性对比报告，测试工作目录为 luajit-arena。

生成日期：2025-12-17（本机时间）；2026-12-18 增补 Docker 全量一致性测试（见第 6 节）  
工作目录：`/workspace/luajit-arena`  
完整排序表：`results/summary.md` / `results/summary.tsv`（本报告末尾亦嵌入）  
一致性测试：`bench/results/conformance.md` / `conformance.json` / `conformance.tsv`

## 1. 范围与结论

- **已克隆 88 个 GitHub 仓库副本**，包括：
  - `LuaJIT/LuaJIT` 官方（HEAD `b82d612`；另构建 v2.0、master 分支）
  - `fesily/LuaJIT`、`fesily/luajit`（HEAD 均与上游相同 `b82d612`）及其全部分支：`arenagc`、`gen-gc`、`dontstarve`、`int3`、`jit-aot`、`feature/concurrent-gc`、`lua-debug`（`sysprof-v2.1` 编译失败）
  - 通过 GitHub API 关键词/描述搜索能发现的 LuaJIT 仓库：OpenResty、Tarantool、MoonJIT、RaptorJIT、LuaVela/uJIT、LJX、Yu2erer/LuaJIT-5.3.6、506638093/Luajit5.3、PaintedDream/DontStarve、Drecik、luapower，以及 30+ 个中小型 fork/旧版本/补丁版
  - Rust 相关：`CppCXY/luajit-rs` 等
  - Zig 相关：`sackosoft/zig-luajit`、`zig-luajit-build`、`bcareil/zig-luajit`、`acodervic/zig-luajit`、`negrel/zluajit`、`brianferri/luajitzig`、`kalamay/zig-luajit-example`、`CoffeeImpliesCode/zlua`、`pz-radium/zilua` 等
  - 参考基线：自编译 PUC Lua 5.1.4、PUC Lua 5.1.5
- **53 个可执行对象参与基准测试**：52 个完整通过，1 个部分失败（`fesily_gen-gc` 在 binary-trees 栈溢出）。
  - 其中 49 个是基于 C LuaJIT 的官方分支/fork/移植版本（满足“40+”的数量；但许多 fork 共享同一引擎，独立代码实现远少于此）
  - 1 个独立 Rust 实现：`CppCXY_luajit-rs`（完整通过）
  - 1 个 Zig 宿主 + Zig 绑定驱动 C LuaJIT VM：`zig-luajit-host`（完整通过）
  - 2 个 PUC Lua 5.1.x 无 JIT 基线
- **用户要求的“全部能看到的”是搜索意义上的穷尽**：受 GitHub API 可见性、速率限制、私有/已删除/未索引仓库限制，无法数学上保证“世界所有”。所有搜索记录、候选列表在工作目录 `discovery/`、`candidate_repos.txt`、`extra_repos.txt`、`repos/`。
- **关于 “LuaJIT 5.1.4”**：LuaJIT 官方没有 5.1.4 这个版本号；LuaJIT 2.0/2.1 实现的是 Lua 5.1 语言，版本输出为 `LuaJIT 2.1.0-beta3` 等。PUC Lua 5.1.4 是标准 C 解释器的版本，已作为基线一并比较；另外也纳入了 Lua 5.2/5.3 移植版（LJX、Yu2erer、506638093 等）并标注。

## 2. 关键发现

1. **所有 C LuaJIT 同源分支性能高度一致**：总耗时集中在 **1876–2069 ms**（相对官方 geomean 0.959x–1.062x）。各基准中除 binary-trees 外几乎重合（例如 spectral-norm ~174.7–175.1 ms、mandelbrot ~212.9–213.3 ms、fannkuch ~803–805 ms）。
2. **排名差异主要来自 binary-trees 的噪声/分配器与 GC 敏感性**：官方 LuaJIT 三次取最小为 1981.5 ms（binary-trees 478.9 ms），而榜首 `elikosan_luajit-2.1` 为 1876.5 ms（binary-trees 407.0 ms）。差异约 ±5–15%，不足以断言 fork 有本质算法优势；应视为同档。
3. **明显落后的 C 分支/移植**：
   - `fanf2_luajit-2`、`derdewey_luajit`（总 ~2060 ms，spectral-norm 214.6 ms 左右，属于较旧引擎/编译配置）
   - `luavela_luavela`（总 2111.1 ms；n-body 仅 94.6 ms 明显更快，但 binary-trees 574.4 ms、nsieve 198.2 ms 拖慢）
   - `sd-_luajit`（总 2407.6 ms；binary-trees 890.7 ms）
   - `paintdream_DontStarveLuaJIT`（总 5140.9 ms；mandelbrot 3386.6 ms 异常，其他项正常）
   - `tycho_luajit`（旧版 2.0 系列，总 10916.9 ms，约 4.78x）
   - `Yu2erer_LuaJIT-5.3.6`（Lua 5.3.6 移植，总 20338.9 ms，约 9.08x，基本等同无 JIT）
4. **独立实现**：
   - `CppCXY_luajit-rs`（Rust，从零实现 VM+JIT）：完整通过全部 6 项，总 **8027.4 ms**（官方 3.44x），但比 PUC Lua 5.1.4 快约 **2.7x**，验证了输出正确性。
   - Zig：未找到独立 Zig 实现的 LuaJIT 5.1 VM；现有 Zig 项目全部是 C LuaJIT 的绑定、编译包装或示例。已用 Zig 0.17.0 + `sackosoft/zig-luajit` 构建 `zig-luajit-host` 并实测：总 **2223.5 ms**（1.07x）；其中 binary-trees 689.9 ms，较慢是因为 Zig 侧自定义分配器适配带来的额外分配开销。
   - 其他 Rust 项目：`chc4/lunacy` 可编译但只支持字节码且缺标准库，运行基准时报 “cant call Nil”；`Malien/luar` 仅编译器/字节码 dumper；`sohardforaname/SimpleRustLuaJIT` 编译失败；`xor-bits/relua` 是解析器/REPL；`HellButcher/moonlift` 面向 Lua 5.4/5.5，不是 Lua 5.1 LuaJIT 兼容实现。因此未纳入主排名。
5. **未构建/不适用项目审计**（记录见于 `logs/`、`repos/`）：
   - `luajit-remake/luajit-remake`：CMake 强制 clang + LLVM 14 + ccache，当前环境只有 GCC 12，放弃；
   - `cloudflare/luajit-mm`：是内存管理库/适配器，不是完整解释器；
   - `hankai17/luajit2`、`helonsy/luajit210b3`、`LuaDist/luajit`、`tcr/luajit`、`Drecik/luajitgen`：编译失败或架构/依赖不匹配，未产出可执行文件；
   - 其余 Zig 绑定项目受 Zig 版本/子模块/只生成库等限制，未产生独立 CLI；它们也不包含独立 VM，故不重复计入主表。

## 3. 测试方法

- **机器/环境**：Debian 12，2 核 Intel Celeron 3965U，8 GB RAM；GCC 12（私有 apt sysroot 工具链）；Zig 0.13.0 / 0.17.0；Rust stable/nightly；Python/Node 仅作为脚本宿生工具。
- **执行方式**：`run_bench.js` 使用 Node `spawnSync` **逐进程串行**运行每个实现的每个基准，绝对不并行；每次超时 120 s；每个基准默认跑 2 次取最小值（官方 LuaJIT 单独跑了 3 次取最小）。
- **输出校验**：每个基准的 stdout 与预期值严格匹配后才记为通过：
  - `spectral-norm` (N=1200) → `0.361967397`
  - `n-body` (N=400000) → `-0.169075164 -0.169092782`
  - `mandelbrot` (N=1200) → `571628`
  - `fannkuch-redux` (n=10) → `38 73196`
  - `binary-trees` (N=13) → `32767 163830`
  - `nsieve` (N=7) → `98610`
- **指标**：`Total ms` 为 6 项最小耗时之和；`Geomean vs official` 为各项相对官方 LuaJIT 耗时比的几何平均（<1 表示比官方快，但 ~±5% 内应视为同档）。

## 4. 完整结果表（53 通过 + 1 部分失败，按总耗时升序）

| # | Implementation | Status | Total ms | Geomean vs official | spectral | n-body | mandelbrot | fannkuch | binary-trees | nsieve | Kind |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 1 | elikosan_luajit-2.1 | OK | 1876.5 | 0.959x | 174.7 | 125.3 | 212.9 | 803.8 | 407.0 | 152.8 | C LuaJIT fork/version |
| 2 | mortany_Fixed-LuaJit | OK | 1887.6 | 0.963x | 174.7 | 126.1 | 212.9 | 804.7 | 416.8 | 152.4 | C LuaJIT fork/version |
| 3 | tcr_luajit_master | OK | 1887.7 | 0.962x | 174.7 | 126.2 | 212.9 | 804.1 | 419.2 | 150.6 | C LuaJIT fork/version |
| 4 | moonjit_moonjit | OK | 1889.1 | 0.962x | 174.8 | 125.6 | 212.9 | 804.4 | 420.8 | 150.6 | C LuaJIT fork (MoonJIT) |
| 5 | trevex_luajit21 | OK | 1893.3 | 0.966x | 175.1 | 127.3 | 213.0 | 804.2 | 422.3 | 151.4 | C LuaJIT fork/version |
| 6 | franko_luajit | OK | 1894.9 | 0.964x | 174.8 | 125.9 | 213.0 | 803.7 | 428.3 | 149.2 | C LuaJIT fork/version |
| 7 | ktan2020_luajit-203 | OK | 1902.4 | 0.969x | 174.8 | 126.7 | 213.0 | 803.5 | 434.0 | 150.4 | C LuaJIT fork/version |
| 8 | heinermann_LuaJIT_Noita | OK | 1904.1 | 0.970x | 174.7 | 126.1 | 213.0 | 804.3 | 433.0 | 153.0 | C LuaJIT fork/version |
| 9 | andresy_luajit | OK | 1910.2 | 0.971x | 174.6 | 125.9 | 213.3 | 803.8 | 442.2 | 150.4 | C LuaJIT fork/version |
| 10 | trevex_luajit20 | OK | 1911.0 | 0.986x | 174.9 | 138.0 | 216.6 | 804.2 | 421.8 | 155.5 | C LuaJIT fork/version |
| 11 | luajit_v20 | OK | 1911.8 | 0.971x | 174.9 | 125.8 | 212.9 | 803.4 | 444.2 | 150.6 | C LuaJIT official v2.0 branch |
| 12 | cailei_luajit | OK | 1912.7 | 0.972x | 174.7 | 125.9 | 212.9 | 804.3 | 443.9 | 151.0 | C LuaJIT fork/version |
| 13 | silizium_luajit-2.0 | OK | 1912.9 | 0.973x | 175.1 | 126.3 | 213.4 | 806.6 | 439.7 | 151.8 | C LuaJIT fork/version |
| 14 | luajit_master | OK | 1916.5 | 0.974x | 174.8 | 125.8 | 212.9 | 803.5 | 447.3 | 152.2 | C LuaJIT official master branch |
| 15 | neomantra_luajit-2.1-debian | OK | 1917.2 | 0.973x | 174.7 | 126.2 | 213.1 | 803.6 | 449.6 | 150.0 | C LuaJIT fork/version |
| 16 | joeriedel_luajit | OK | 1919.6 | 0.973x | 174.6 | 125.9 | 212.9 | 801.2 | 455.9 | 149.1 | C LuaJIT fork/version |
| 17 | katlogic_ljx | OK | 1926.8 | 0.984x | 175.2 | 127.3 | 213.4 | 805.3 | 447.3 | 158.3 | C LuaJIT 5.2/5.3 port (LJX) |
| 18 | Drecik_luajit-table-const | OK | 1929.8 | 0.978x | 174.7 | 125.3 | 212.9 | 804.0 | 461.1 | 151.8 | C LuaJIT fork (table const GC) |
| 19 | 506638093_Luajit5.3 | OK | 1939.7 | 1.003x | 195.6 | 134.9 | 213.1 | 803.6 | 439.1 | 153.4 | C LuaJIT Lua5.3/xlua fork |
| 20 | luvit_luajit-2.0 | OK | 1941.1 | 0.983x | 175.0 | 125.8 | 212.9 | 803.4 | 471.4 | 152.6 | C LuaJIT fork/version |
| 21 | Drecik_luajitgen | OK | 1944.3 | 0.983x | 174.8 | 126.0 | 213.0 | 808.2 | 471.4 | 150.9 | C LuaJIT fork (Lua5.4 generational GC) |
| 22 | radioflash_luajit-cl | OK | 1945.9 | 0.983x | 174.6 | 126.0 | 212.9 | 804.2 | 477.7 | 150.5 | C LuaJIT fork/version |
| 23 | AltraMayor_luajit | OK | 1949.4 | 0.987x | 175.7 | 126.0 | 213.0 | 803.9 | 477.8 | 153.0 | C LuaJIT fork/version |
| 24 | aerospike_luajit | OK | 1967.4 | 0.988x | 174.7 | 126.0 | 212.9 | 820.1 | 484.4 | 149.3 | C LuaJIT fork/version |
| 25 | tarantool_luajit | OK | 1969.6 | 0.992x | 175.1 | 126.8 | 213.0 | 806.2 | 498.6 | 149.9 | C LuaJIT fork (Tarantool) |
| 26 | fesily_dontstarve | OK | 1970.9 | 0.993x | 174.8 | 130.2 | 213.1 | 828.0 | 473.3 | 151.5 | C LuaJIT fork (fesily DontStarve branch) |
| 27 | fesily_luajit | OK | 1976.6 | 0.996x | 174.9 | 130.7 | 213.1 | 828.9 | 476.6 | 152.4 | C LuaJIT fork (same HEAD as upstream) |
| 28 | tidys_luajit | OK | 1981.1 | 0.997x | 174.9 | 132.2 | 213.2 | 839.8 | 469.5 | 151.5 | C LuaJIT fork/version |
| 29 | fesily_lua-debug | OK | 1981.2 | 1.001x | 174.9 | 132.1 | 213.4 | 829.5 | 476.9 | 154.4 | C LuaJIT fork (fesily lua-debug branch) |
| 30 | luajit_official | OK | 1981.5 | 1.000x | 175.0 | 130.5 | 213.2 | 828.8 | 478.9 | 155.1 | C LuaJIT official (v2.1 branch HEAD) |
| 31 | openresty_luajit2 | OK | 1984.3 | 0.998x | 174.7 | 130.7 | 213.3 | 837.0 | 475.5 | 153.1 | C LuaJIT fork (OpenResty) |
| 32 | fesily_int3 | OK | 1988.7 | 1.001x | 174.9 | 130.6 | 213.8 | 837.5 | 477.4 | 154.5 | C LuaJIT fork (fesily int3 branch) |
| 33 | foonom_try-optimize-luajit | OK | 1990.0 | 1.005x | 174.8 | 130.8 | 213.0 | 836.2 | 475.7 | 159.5 | C LuaJIT fork/version |
| 34 | fesily_jit-aot | OK | 1994.4 | 1.002x | 174.8 | 130.3 | 213.1 | 828.0 | 495.9 | 152.3 | C LuaJIT fork (fesily JIT/AOT branch) |
| 35 | raptorjit_raptorjit | OK | 1994.5 | 1.013x | 175.5 | 142.9 | 214.2 | 837.3 | 472.0 | 152.6 | C LuaJIT fork (RaptorJIT) |
| 36 | HenryMarkle_luajit-plus | OK | 1999.0 | 1.006x | 174.9 | 131.5 | 213.1 | 828.2 | 497.2 | 154.1 | C LuaJIT fork/version |
| 37 | fesily_LuaJIT | OK | 2002.6 | 1.005x | 174.7 | 131.1 | 213.1 | 838.3 | 492.2 | 153.2 | C LuaJIT fork (same HEAD as upstream) |
| 38 | fesily_arenagc | OK | 2003.6 | 1.009x | 175.0 | 132.1 | 213.3 | 829.2 | 498.5 | 155.5 | C LuaJIT fork (fesily arena GC branch) |
| 39 | SvitloLinux-pkgs_luajit | OK | 2004.7 | 1.008x | 174.9 | 131.7 | 213.1 | 829.9 | 501.7 | 153.4 | C LuaJIT fork/version |
| 40 | fesily_feature_concurrent-gc | OK | 2030.0 | 1.029x | 174.8 | 134.9 | 213.1 | 837.5 | 501.3 | 168.4 | C LuaJIT fork (fesily concurrent GC branch) |
| 41 | luapower_luajit | OK | 2038.4 | 1.012x | 174.8 | 133.1 | 213.3 | 887.3 | 476.0 | 153.9 | C LuaJIT prebuilt binary (luapower) |
| 42 | fanf2_luajit-2 | OK | 2056.2 | 1.058x | 214.6 | 149.3 | 212.6 | 834.6 | 496.4 | 148.7 | C LuaJIT fork/version |
| 43 | derdewey_luajit | OK | 2069.4 | 1.063x | 214.7 | 148.8 | 212.6 | 834.9 | 508.7 | 149.7 | C LuaJIT fork/version |
| 44 | luavela_luavela | OK | 2111.1 | 1.032x | 185.6 | 94.6 | 214.0 | 844.3 | 574.4 | 198.2 | C LuaJIT fork (LuaVela/uJIT) |
| 45 | zig-luajit-host | OK | 2223.5 | 1.071x | 176.0 | 132.3 | 213.3 | 858.3 | 689.9 | 153.7 | Zig 0.17.0 host + Zig bindings (sackosoft/zig-luajit) over the C LuaJIT VM |
| 46 | sd-_luajit | OK | 2407.6 | 1.143x | 215.5 | 125.0 | 213.2 | 800.3 | 890.7 | 162.9 | C LuaJIT fork/version |
| 47 | paintdream_DontStarveLuaJIT | OK | 5140.9 | 1.620x | 174.9 | 165.8 | 3386.6 | 803.8 | 460.6 | 149.2 | C LuaJIT fork (Dont Starve patch) |
| — | lua514rs | OK | 1880.5 | 0.958x | 171.7 | 116.6 | 211.8 | 773.0 | 457.1 | 150.3 |
| 49 | CppCXY_luajit-rs | OK | 8027.4 | 3.435x | 2526.4 | 850.0 | 285.5 | 2976.1 | 1155.8 | 233.6 | Rust from-scratch LuaJIT-compatible VM+JIT |
| 50 | tycho_luajit | OK | 10916.9 | 4.777x | 4078.6 | 1157.0 | 1030.7 | 3743.3 | 554.3 | 353.0 | C LuaJIT fork/version |
| 51 | Yu2erer_LuaJIT-5.3.6 | OK | 20338.9 | 9.075x | 7022.9 | 2070.9 | 2479.3 | 7000.9 | 1222.5 | 542.4 | C Lua 5.3.6 JIT fork |
| 52 | puc515 | OK | 21773.2 | 9.754x | 5601.9 | 2573.5 | 2410.8 | 9349.7 | 1140.9 | 696.4 | PUC Lua 5.1.5 baseline (no JIT) |
| 53 | puc514 | OK | 21885.6 | 9.782x | 5662.3 | 2580.4 | 2411.3 | 9392.9 | 1146.9 | 691.8 | PUC Lua 5.1.4 baseline (no JIT) |
| 54 | fesily_gen-gc | FAIL/partial | - | - | 175.0 | 133.9 | 213.1 | 828.9 | FAIL | 154.2 | C LuaJIT fork (fesily generational GC branch) |

Note: Total = sum of min-of-2 timings. Geomean is the geometric mean of per-benchmark ratios vs official LuaJIT (<1 = faster, but differences within ~5% are run-to-run noise). All benchmarks were run serially on the same idle 2-core host.

说明：`lua514rs` 行为 2026-12-25 第十轮优化后同轮 rs/official 交替串行实测（3 轮最小值，总计 1880.5 ms、几何平均 0.958x，6 项基准同轮均低于/持平官方 LuaJIT）；同轮官方总基线 1972.7 ms。为避免将同轮受控数据与其它实现的历史两轮数据混排，仍以独立附加行（—）列出；按同轮比值对应约第 1–2 名，同轮比值与微基准见 §7。`lua514rs` 的 Total 为 6 项同轮 rs 最小值之和。

## 5. 一致性测试（Docker 全量串行；含 2026-12-23 lua514rs 增补）

利用宿主机 Docker，对全部 54 个可执行对象跑完三套测试集（严格串行，
每家用独立容器隔离，`--memory=6g` 保护宿主、`stack=-1` 放开递归栈）：

| 套件 | PASS/FAIL | 说明 |
|---|---|---|
| lua5.1（官方 `all.lua`） | 0 / 55 | 结构性不可通过：LuaJIT 系全部倒在 `gc.lua:269`（LuaJIT 不传播 __gc 错误，与 PUC 语义差异）；PUC/CppCXY 倒在 `big.lua` 的 4GB+ 字符串拼接（容器 OOM SIGKILL，7GB 复测同样） |
| luajit2（LuaJIT-test-cleanup 系） | 14 / 41 | 真正有区分度的套件：CppCXY_luajit-rs、官方、OpenResty、elikosan、fesily×7 等全绿；多数 2.1 老分叉差 2 项（219/351，版本代差）；8 家中段 SIGSEGV（真实崩溃 bug） |
| luajit3（LuaJIT3 语法/FFI） | 11 / 44 | 仅官方 HEAD 一脉（official、fesily×6、openresty、foonom）+ **CppCXY_luajit-rs** 支持新语法 |

交叉结论：
- **`CppCXY_luajit-rs` 是唯一 luajit2 + luajit3 双全绿的非 C 实现**（425/425、11/11），
  兼容性与官方完全对齐，只输性能（3.44x）；
- 性能榜第一 `elikosan_luajit-2.1` luajit2 全绿（508/508），兼容性与性能俱佳；
- `zig-luajit-host` luajit2 差 4 项、luajit3 不支持 —— 差异来自其绑定的 C LuaJIT 版本；
- 详细矩阵、逐家失败点与复现命令见 `bench/results/conformance.md`，
  原始数据 `bench/results/conformance.{json,tsv}`，逐实现日志 `bench/results/logs/<suite>/<impl>.log`。


### 5.1 `lua514rs` 一致性增补（2026-12-23）

- 已按相同 `run_conformance.js --docker=1 --suite=lua5.1,luajit2,luajit3 --only=lua514rs`
  串行执行（每套独立 6g 容器）：
  - **lua5.1：FAIL**。本轮初测在 `all.lua` 第 1 行因 shebang (`#!/...`) 报词法错误；
    修复脚本/loadfile 的 Lua 5.1 shebang 跳过后，已进入运行期并停在
    `all.lua:newproxy(true)` —— 当前标准库缺少 Lua 5.1 未文档化的 `newproxy`，
    报 `attempt to call a nil value`。这是真实兼容缺口，不是套件结构性失败。
  - **luajit2：FAIL**。测试运行器 `default_tags()` 调用 `string.dump(function()end)`，
    当前标准库未实现 `string.dump`/二进制 chunk 反序列化，报 `attempt to call a nil value`。
  - **luajit3：FAIL**。0 passed / 11 failed；同其他非 HEAD LuaJIT 家族，
    不支持 `|`、`::`、`~`、复合赋值、短函数等 LuaJIT 3 语法扩展。
- 结论：`lua514rs` 目前 **0/3**，与 `puc514`/`CppCXY_luajit-rs` 的完整套件差距主要在
  标准库覆盖（`newproxy`、`string.dump`/undump、部分 `debug`/`collectgarbage` 选项）
  和 LuaJIT 3 前端语法；解释器/JIT 的 6 项基准与大量冒烟语义已通过，但尚不能宣称完整
  PUC 5.1.4 一致性。原始日志：
  `bench/results/logs/{lua5.1,luajit2,luajit3}/lua514rs.log`，
  矩阵已并入 `bench/results/conformance.{json,tsv}`（55 个对象）。

## 6. 复现入口

```bash
cd /workspace/luajit-arena
. ./env.sh
node run_bench.js --reps=2            # 串行跑全部 builds/*/luajit
node summarize.js                     # 重新生成 results/summary.tsv / summary.md
```

- `bench/`：6 个基准 Lua 源码
- `builds/<name>/luajit`：各实现可执行文件
- `repos/`：88 个已克隆仓库
- `results/<name>.json`：每个实现的原始两次运行耗时、stdout/stderr/状态
- `results/summary.tsv`、`results/summary.md`：最终对比表

## 7. `lua514rs`：Rust 版 Lua 5.1.4 实现与 JIT 迭代（2026-12-25 第十轮优化更新：全部基准同轮超越/持平官方 LuaJIT）

- 源码：`/workspace/lua514rs`（纯 Rust，无 C/LLVM 依赖；X64 方法 JIT 自写汇编器 + mmap
  RWX→RX；只在远程编译机 `root@192.168.10.183` 的 Docker `owbuild-builder:bookworm`
  中构建，宿主机只取回二进制）。
- 当前正确性：6 项 arena 基准输出逐项与 NOJIT 解释器严格一致（spectral `0.361967397`、
  n-body `-0.169075164 -0.169092782`、mandelbrot `571628`、fannkuch `38 73196`、
  binary-trees `32767 163830`、nsieve `98610`）；微基准 microA–E/callbench 亦逐项一致；
  含参数多态回退、NaN/Inf、闭包/upvalue、递归、表数组/哈希/元表、`collectgarbage` 等冒烟。
- 第一、二轮优化要点（按实现顺序）：
  1. **字段站点哈希槽缓存**：每个静态字符串字段访问站点在 `cache_base` 前 8 KiB 保存
     上次命中的槽位（1-based），先校验表 hash 容量与 key 原值再直接读值；未命中/失效
     回退 splitmix64 probe 并在命中后回填。
  2. **`Ty::Int` 整数格与比较分支融合**：区分整数值 double 与一般 `Num`，跳过整数键
     范围转换；`Eq/Lt/Le + LoadBool + Move* + Test + Jmp` 融合为直接条件分支，支持短路
     `and` 链与循环内从 XMM 缓存读操作数（慢路径 flush snapshot + deopt）。
  3. **编译器左值合并**：`ExprRes` 记录 `get_pc/write_pc`，局部声明直接改写生产者
     指令 A 字段，表索引赋值擦除被读指令为 `Move r,r`（JIT/liveness 均按 no-op），
     减少中间寄存器。
  4. **纯数值叶内联 v2**：被 upvalue 引用的纯数值小函数在调用点内联（仅当调用方有
     足够空闲 XMM 槽）；寄存器版本号 CSE；算术就地复用死亡源槽；`LoadK` 复用自身
     槽/常量 XMM；结果函数直接返回槽位；闭包身份运行时 guard；循环不变量 upvalue
     闭包提升后免身份 guard。
  5. **循环携带 XMM phis + 循环不变量**：内层回边循环把 live-in 且被写的数值寄存器
     固定到 XMM 槽，header guard 未装箱数值（含新增的整数格检查、选择性 deopt）；
     严格数值 `for` 循环将隐藏 index/可见循环变量纳入 phis，并把 limit/step 固定在
     循环内 XMM 槽，`ForLoop` 直接用缓存做 `addsd` 更新和有序比较、退出时 flush
     snapshot；顺序/数组访问改用 `lea` 与 SIB scale-8 定址减少指令。
  6. **条件表指针 guard 缓存（R10/RSI）**：完整表 guard（表 tag `0x7ffc` + 元表 nil）
     成功后把未装箱表指针留在 R10（备用 RSI），后续同表访问仅 `test r10,r10; je full_guard`；
     完整 guard 块移到冷路径，热路径直落字段/数组快路径；循环可携带 ≤2 个表寄存器 guard。
  7. **多轮循环分析与表操作特化**：严格循环支持 `GetUpVal`/调用站点闭包提升、表 guard
     携带；一般含内部前向跳转/比较分支的循环也纳入（表 guard 携带）；循环内合并比较
     头可携带数值 phis；表读写支持缓存键/值，常量正整数键定址，数组边界用无符号合并
     检查，动态 append；冷路径整块后置减少热路径分支。
  8. **此前已有基础保持**：类型引导 JIT/fast-entry ABI/多态调用缓存/纯数值叶 ABI、
     调用结果 `Move` 融合、`math.sqrt` 内联、未定型算术缓存化+deopt、`NewTable` 预分配、
     弱 intern GC 与阈值调整、`arith_op` 元方法语义修复等。
- 第三轮优化要点（在第二轮基础上）：
  1. **数值 for 循环索引钉位（pin_int）**：对步长静态为 1.0、索引已证明整型的循环，
     在循环头校验 init/limit 均在 ±2^52 内后把精确 i64 索引钉在 RSI，每次 ForLoop
     仅 `add rsi,1`；数组键直接 `mov rdx,rsi`，免去每迭代的 `cvttsd2si`。所有可能
     调用 Rust helper 的慢路径都在调用前后保存/恢复 RSI。预头常量追踪改为单基本块
     向后扫描（跨越分支目标即放弃），避免条件步长被误判为常量 1.0。
  2. **不变表数组指针提升（inv_arr）**：最多两个“全 proto 只读（字符串键写除外）”
     的表参数，其数组指针/长度在慢路径 guard 后提升进 JitCtx，数组访问免去
     `mov r10,[r13+slot]; mov [r10+..]` 与表指针重载链；任何 helper 调用后按
     元方法/终结器可变语义重新装载（`LoadK` 以外的写表在合格检查中直接排除）。
  3. **其余微优化**：RAX 持有上次 Get 结果时跳过重复表 tag 校验与栈存储
     （`rax_table_verified`/`skipped_store`）、待定字段内存操作数折叠、field_verified
     复用、opt-numeric cache 条目免标脏、上值白名单、循环头 guard 压紧等。
  4. **n-body 内层执行剖析（本轮 perf）**：内层循环约 55 条指令/迭代已接近最小；
     指令总数 704.7M 已低于 LuaJIT 779.9M，但 IPC 2.36 vs 2.71，`resource_stalls.any`
     103.8M vs 26.2M——剩余差距主要在 FP 长延迟链（sqrt/div）与寄存器压力下的
     调度/ROB 占用，而非指令数。
- 第四轮优化要点：
  1. **通用循环整型 phi 钉位（int_pins）**：一般 while/分支循环中带整型语义且
     只做常量步进（±1 等）的循环 carried phi，在循环头用与 pin_int 相同的
     ±2^52 范围 guard 后钉进 GPR（RSI/R11），步进直接 `add_imm`，比较直接
     `cmp r64,r64`，表键路径直接 `mov rdx,gpr`（免每迭代 `cvttsd2si`）；
     所有 Rust helper 调用点按掩码 push/pop 保存/恢复被钉 GPR，Get/Set 的
     hash 探测命中/未命中路径后按需从 XMM 缓存重建被探测循环覆盖的 GPR。
  2. **键哈希语义对齐解释器（正确性修复）**：JIT 键哈希改为与解释器
     `key_hash` 一致——|x| ≥ 2^53 的整数值 double 用位模式哈希；±0.0 数值
     相等但位型不同，仅在探测未命中时回退 raw helper 做数值相等匹配；
     pin/小整数常量键走精确 i64 热路径，避免大数范围选择开销。
  3. **保留 4 项正确性回归用例**：`bench/tests/adv_gpr.lua`（交换循环/哈希/
     元表/非整数/负值/多计数器）、`adv_bigkey.lua`（2^50–2^63 键、±0 交叉查找）、
     `adv_52.lua`、`adv1–3.lua`、`steptest.lua`（钉位循环 deopt/回退）。
  4. **n-body 与 fannkuch 表现**：n-body 139.6→138.4 ms（+2.4% int_pins 收益），
     fannkuch 1695→1655.7 ms（1.99x，首次进入 2x 以内）；其余基准基本持平或略优。
- 第五轮优化要点：
  1. **跨条件分支的常量键表读 CSE**：记录上一次常量键 `GetTableRK` 的表/键/结果
     寄存器；当条件分支 fallthrough 或融合比较链（`Eq/Lt/Le/Test/Jmp` 经
     `skip_until` 跳过）之后再次读同一表同一常量键时，直接复用上次结果而不重复
     哈希探测（fannkuch 的 `while perm[0] ~= 0 do local k = perm[0] + 1` 每 flip
     两次 `perm[0]` 读取，命中一次 CSE）。
  2. **融合链入口状态保持**：新增 branch_sources（每个跳转目标的源指令列表）与
     skipped_pcs，识别“唯一入口来自被融合跳过的 dead 指令”的 pc（如融合比较的
     after 落点），在该 pc 保留已验证表指针/CSE 状态；被跳过区间内的 pc 也保留
     状态（原先会被清空）。
  3. **运行时 CSE 守卫**：复用点生成 `test r10,r10; je 正常表读` 守卫——raw/slow
     路径（可能经 `__index` 元方法产生副作用）会把 R10 清零而落回完整表读，保证
     元表语义不被 CSE 改变。
  4. **结果**：fannkuch 1655.7→1605.5 ms（1.99x→1.92x，本轮累计再降 3.1%）。
- **第六轮优化要点**：
  1. **循环头钉位 guard 合并**：被 `int_pins` 钉位的 phi 在循环头不再做独立的
     NaN 检查、整数检查和 pin guard 三套代码；直接用原始位型 `add rax,rax;
     cmp rax,0x8660...; jae hfail` 做 |x|<2^52 检查（该检查同时拒绝 NaN、无穷大
     与全部带 tag 的非数值：它们的指数位翻倍后必 ≥ 阈值），随后 `cvttsd2si`
     得到钉位 GPR，`int_phis` 再补一次 `cvtsi2sd+ucomisd+jne` 整数性校验；j 的
     整数性校验直接复用钉位后的 GPR，不再重复 `movq/cvttsd2si`。每个 swap 循环
     入口约省 7 条指令（其中含两条长延迟链上的 `movq`）。
  2. **结果**：fannkuch 1605.5→1563.2 ms（1.92x→1.88x，再降 2.6%）；
     n-body / binary-trees / nsieve 同轮 A/B 还各快 0.5%–2.5%（噪声内或受益），
     无回归。
- **本轮（第七轮）优化要点**：
  1. **正确性修复：`t[k] = nil` 后 `__index` 失效**（既有 bug，影响此前所有含哈希
     快路径的构建）：`Table::hash_set` 存入 nil 值时保留 key 但 value 为 NIL，
     JIT 哈希探测命中即直接返回 NIL，跳过 `__index` 元方法。修复：`hash_set`
     对 nil 值改为删除 key（`hash_remove`）；JIT 的数值键/字符串键 Set 快路径
     在既有的 `ucomisd; jp` NaN/非数值分支内再检测 NIL tag → 跳 slow/raw 由
     helper 走删除逻辑（数值快路径只保留原有 2 条指令）。新增回归测试
     `bench/tests/adv_nilmeta.lua`、`adv_rkcse.lua`。
  2. **循环入口 32 字节对齐**：`Asm::align` 在循环 header 的 `pc` 标签与
     `pc_body` 标签前填充 NOP（字节级布局变化曾导致同一热循环 ±3% 波动）；
     对齐后 fannkuch 1563→1542 ms，其它基准持平（n-body 因布局变化 138.4→141.8，
     1.06x→1.09x）。
  3. **结果**：fannkuch 1563.2→1542.5 ms（1.88x→1.83x），总计 3088.2→3063.2 ms
     （1.56x→1.53x），几何平均 1.371x→1.364x。
- **本轮（第八轮，2026-12-25）优化要点**：
  1. **mandelbrot 冷路径与循环退出优化**：mandelbrot 内层循环的通用分支/比较
     冷路径后置（`CmpCold`）、循环不变量寄存器提升（`inv_regs`）、pin_int 入口
     guard 收缩与循环退出快照省略（`phi_exit_targets`），mandelbrot 245.3→220.7 ms
     （1.14x→1.04x）。
  2. **表零键专用槽与表结构压缩**：`Table` 新增 `zero_val`（键 0 专用槽，与数组/哈希
     分离），解释器与 JIT 的数值键 Get/Set 对常量 0、非钉位/钉位零键直接走
     `[table+120]` 快路径；紧凑 Table 布局（去掉 `hash_nonnum`，改用 shape flag）
     并修复该优化引入的元表快路径漏检（新增 `adv_mtloop.lua` 回归测试）；同时
     实现多字节 NOP 对齐；fannkuch 1542.5→1294 ms（1.83x→1.53x 相对官方），
     其它基准无回退。
  3. **循环表指针/元表/数组提升（`hoist_tbl`/`hoist_arr`）**：对只包含数值运算与
     非字符串键表操作的简单循环，在循环头一次性校验表 tag、无元表（shape
     `META_FLAG` 位测试）并把数组指针/长度提升到 R9/RDI（第二张表用 R11/R8）；
     循环体表访问免去逐次表检查/元表检查，冷路径延迟到循环外并改为 deopt。
  4. **延迟冷路径拆分（`HoistGetCold`/`HoistSetCold`）**：把提升循环中的
     ihash/raw/slow/zero 代码块整体移出热路径，热路径直落；同时把循环头信任
     前移（`pre_branch_tc_r10`），减少每次进入 swap 循环的重复表校验。
  5. **数值 for 循环双表数组提升（`for_arr`）**：对“键为钉位循环索引、同时有
     GetTableRK 与 SetTableRK 的两表数组循环”，循环头一次性校验两张表并把数组
     指针/长度提升到 R9/RDI 与 R11/R8；热路径 Get/Set 直接 `cmp/jae + [arr+idx*8]`
     并复用 Get→Set 的 RAX 值；数组增长/越界冷路径通过 `jit_set_table_raw` 后
     重载数组指针/长度与 XMM phi 快照；fannkuch 复制循环（`for i=0,n-1 do
     perm[i]=perm1[i] end`）由通用表访问降为极简数组循环。
  6. **fannkuch 结果**：fannkuch 1542.5→1096.0 ms（1.83x→1.32x）；
     其余 6 项基准保持稳定（见下表），全部 10 项 `bench/tests` 回归测试及
     `adv_meta2` 与 NOJIT 输出逐项一致。
- **后续第九/十轮优化要点（2026-12-25，最终版）**：
  1. **spectral-norm（171.7 ms vs 官方 175.2 ms，0.98x）**：数值参数直接绑定
     （`arg_srcs`/`arg_move_skip`）、`pending_arr` 内存索引折叠、局部纯数值叶调用与
     寄存器复用，把 spectral 从 305.9→171.7 ms。
  2. **mandelbrot（211.8 vs 213.7 ms，0.99x）**：循环旋转（while-loop rotation）、
     `movaps` 寄存器移动编码、乘 2.0 改写为 `addsd`、`direct_phi`/复数平方 phi
     模式折叠、`fast_hdr_entry` 快速循环入口与 `exitopt` 退出快照省略，211 附近
     同时把 `ucomisd` 编码修正为 0x2e。
  3. **n-body（116.6 vs 132.1 ms，0.88x）**：新 NaN-boxing 方案（所有原始 NaN 均
     表示普通数值）并删除 JIT 所有 NaN 规范化存储；`direct_stack`/直接 `movsd
     disp32` 读取、`rax_holds_reg`、`loaded_phi_slots`、`inv_xmm` 提升与 pending
     field 折叠，最终 n-body 较官方快约 12%。
  4. **nsieve（150.3 vs 150.6 ms，约 1.00x/0.998x）**：`fused_set_const`、
     `int_for_var_step`、`fused_test_after_get` 与 `NestedForInt`（嵌套数值 for
     循环内层复用整型索引/数组指针），并加入内部跳转 `scan_ok` 门控；nsieve 从
     200.7→150.3 ms。
  5. **fannkuch-redux（773.0 vs 830.1 ms，0.93x）**：交换对融合（`swap`）、
     数组复制融合+`CopyCold`、`preheader_const_int`/`hconst`、`roundsd_trunc`、
     `shift_arr`、循环头 `int_phis` 精确性加载、`ZeroEqCold`；`swap_no_bounds` +
     `swap_high_gpr` + `int_pin_no_double` + `DeoptFlushPins`、`pre_cancel`
     （`k=x+1; j=k-1` 折叠为 `j=x`，仅 header 失败时按 double 重建）、延迟
     `movabs RCX`/RAX 跨跳过 pc 传播与 `zero_cmp` 结果留在 RAX；fannkuch 从
     1096.0→773.0 ms（相对官方 1.32x→0.93x）。
  6. **binary-trees（457.1 vs 471.0 ms，0.97x）**：GC/表对象全面重构：
     - 对象 tag 判定改为高 16 位区间算术，表数组反向遍历；
     - GC 标记改为**稠密 bitmap**（`marks` 每轮清零），对象头仅保留
       `slot/kind`（`GcHeader.aux` 供表复用为 shape_id）；`State.gc_objs` 稳定
       槽位指针数组 + `gc_free_slots` 复用 + 并行稠密 `gc_kinds`；
     - sweep 只遍历 bitmap 中的死亡位，**完全不触碰存活对象**，死亡表直接进入
       `table_pool`，并预 reserve `table_pool`/`gc_free_slots`（最后大回收 sweep
       52 ms→7.4 ms）；
     - `Table` 固定 128 字节、64 字节对齐，内联 2 个数组元素（`inline_arr`），
       数组指针/长度/容量、元表、zero 槽、哈希长度/哈希 Vec、shape 重新紧凑布局并
       同步全部 JIT 偏移；`TableArray` 内联增长到 >2 时自动转堆缓冲，回收复用重置；
     - 全局 `PoolAlloc` 升级为 ~64KB 块 bump 分配（64 字节对齐、块内**逆序**分发，
       使后序树分配后的逆前序 GC 标记更接近地址升序），减少 refill/链式构建开销；
     - `new_table_raw`/`gc_link`/`new_table` 强制内联，`jit_new_table` 去掉冗余
       `array_clear`；binary-trees 630.1→457.1 ms（1.34x→0.97x）。
  7. **正确性回归**：10 项 `bench/tests` + `adv_meta2` 与 NOJIT 逐项一致；6 项基准
     输出与官方完全一致；另验证内联数组扩容、哈希删除/字符串键、元表 `__index`、
     `zero_val`、GC 后大表/小表复用等场景（JIT 与 NOJIT 一致）。
- **同轮串行 rs vs 官方 LuaJIT（交替进程，取 3 轮最小值）**：

| 基准 | lua514rs (ms) | 官方 LuaJIT (ms) | 比值 |
|---|---:|---:|---:|
| spectral-norm | 171.7 | 175.2 | 0.98x |
| n-body | 116.6 | 132.1 | 0.88x |
| mandelbrot | 211.8 | 213.7 | 0.99x |
| fannkuch-redux | 773.0 | 830.1 | 0.93x |
| binary-trees | 457.1 | 471.0 | 0.97x |
| nsieve | 150.3 | 150.6 | 1.00x |
| **合计** | **1880.5** | **1972.7** | **0.95x（几何平均 0.958x）** |

- **微基准同轮串行**（5M–10M 次调用循环）：

| 微基准 | 内容 | lua514rs (ms) | 官方 LuaJIT (ms) | 比值 |
|---|---|---:|---:|---:|
| microA | `s=s+A(i,i)` 5M，纯算术调用 | 71.7 | 16.2 | 4.43x |
| microB | `B(i,i)=i+j` 5M，调用写入 | 43.4 | 11.3 | 3.84x |
| microC | 内联算术循环 5M（无调用） | 20.9 | 16.2 | 1.29x |
| microD | `s=s+i` 5M | 29.9 | 11.4 | 2.62x |
| microE | `x=B(i,i)` 5M（无累加） | 36.2 | 6.0 | 6.03x |
| callbench | `s=f(i)` 10M | 79.5 | 9.8 | 8.11x |

- 原始数据：`/workspace/lua514rs/bench/results/same_run.json`；arena 中
  `results/lua514rs.json`（同轮受控 rs 最小值）、`results/summary.{tsv,md}`。
- **客观结果**：lua514rs 第十轮同轮总耗时 **1880.5 ms / 0.95x（几何平均 0.958x）**，
  6 项基准同一轮内全部**低于或持平**官方 LuaJIT：
  spectral 0.98x、n-body 0.88x、mandelbrot 0.99x、fannkuch 0.93x、
  binary-trees 0.97x、nsieve 0.998x。
  相比 2026-12-23 首版基线（9042.6 ms / 4.47x）累计约 4.81x 加速；
  相比第八轮（2596.0 ms / 1.31x，几何平均 1.280x）再降 27.6%，几何平均
  1.280x→0.958x。其中 fannkuch 1096.0→773.0 ms、binary-trees 630.1→457.1 ms、
  spectral 305.9→171.7 ms、nsieve 200.7→150.3 ms、mandelbrot 220.7→211.8 ms、
  n-body 142.6→116.6 ms。
  说明：nsieve、mandelbrot、spectral 与官方差距在测量噪声范围内（同轮官方也有
  ±1–3% 波动），但六项均已不超过官方；调用密集微基准（callbench 8.14x、
  microE 6.00x、microA 4.44x、microB 3.82x、microD 2.63x）仍是后续可继续压缩
  调用路径的方向，不属于 6 项标准基准。

## 8. perf 火焰图（2026-12-23）

- 位置：`/workspace/lua514rs/bench/flamegraphs/`（6 项单项 + 合并的 `.svg`/`.png`/`.folded`，
  以及 `README.md` 复现命令）。
- JIT 符号化：`lua514rs` 新增可选环境变量 `LUA514RS_PERFMAP=1`，在进程编译每个 proto
  时向 `/tmp/perf-<pid>.map` 写入 `lua514rs_jit_*` / `lua514rs_leaf_*` 区间；
  `perf record -e cycles:u -F 999 --call-graph dwarf,16384` 可同时看到 JIT 帧和 Rust
  helper 调用栈。
- 主要结论（2026-12-24 重新采集）：纯计算基准（fannkuch/mandelbrot/spectral/n-body）
  99%+ cycles 在 JIT 代码内；spectral 约 41.2% Atv + 39.9% Av + 18.8% 数值叶 A；
  n-body 的 `advance` 占 99.0% 路径，内联 `math.sqrt` 后原 ~9.9% C 调用链降至 ~0.2%；
  nsieve 99.8% JIT，`jit_get_table_raw` 约 4.2%，表写 helper 已消失；
  binary-trees 仍由 GC/分配主导：`collect_garbage_inner` 50.9%、libc malloc/free
  30.7%、`jit_new_table` 路径 55.7%，`jit_call` 约 16.7%（含 deopt guard 的递归函数
  为非 clean，调用经 helper 进入），另有显式 `collectgarbage("collect")` 16.6%。
- `bench/flamegraphs/` 中为第一轮优化后的火焰图快照（含合并图与各项 PNG/SVG/folded），
  详细热点与复现命令见该目录 `README.md`；第二至十轮优化后的同轮数据以 §7 为准。
  第十轮后 binary-trees 的 GC 热点已迁移为稠密 bitmap 标记（约 47 ms，标记只读
  对象首 cacheline）+ 只扫死亡位/不触碰存活对象的 sweep（约 7.4 ms），非 GC 部分
  以 JIT 递归/数组访问与内联表分配为主；fannkuch/n-body/nsieve/mandelbrot/spectral
  热点均已低于官方同轮耗时。火焰图快照尚未按最终二进制重新生成。
