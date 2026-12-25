# 基准与微基准说明

本目录包含 `lua514rs` 的官方风格基准、密集微基准、诊断探针、回归测试、同轮结果与历史火焰图。性能测量方法和详细结果见 [`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md)。

## 1. 目录内容

```text
bench/
├── spectral-norm.lua      # 6 项官方基准
├── n-body.lua
├── mandelbrot.lua
├── fannkuch-redux.lua
├── binary-trees.lua
├── nsieve.lua
├── microA.lua ... microE.lua  # 密集微基准
├── callbench.lua          # 高频小函数调用微基准
├── probe.lua / probe2.lua / probe3.lua / probe4.lua  # 调试探针
├── results/same_run.json  # 同轮串行 rs vs 官方 LuaJIT 结果
├── tests/                 # 10 个对抗/回归测试（见 tests/README.md）
└── flamegraphs/           # perf 火焰图历史快照与说明
```

## 2. 六项官方基准

这些脚本只使用 Lua 5.1 标准库，默认规模内置于脚本中，也可通过第一个命令行参数覆盖（脚本读取 `arg[1]`）：

| 脚本 | 默认参数 | 测什么 | 预期输出（严格匹配） |
|---|---:|---|---|
| `spectral-norm.lua` | `N=1200` | 通过 `A/Av/Atv` 迭代计算 spectral norm，覆盖数值循环、函数调用、数组访问与浮点运算 | `0.361967397` |
| `n-body.lua` | `N=400000` | 5 体太阳系数值积分，覆盖浮点算术、`math.sqrt` 内联与表字段访问 | `-0.169075164 -0.169092782` |
| `mandelbrot.lua` | `N=1200` | Mandelbrot 集合像素计数，覆盖嵌套循环、条件分支与复数平方 | `571628` |
| `fannkuch-redux.lua` | `n=10` | 全排列翻转统计，覆盖数组交换/复制、整数索引与哈希/数组访问 | `38 73196` |
| `binary-trees.lua` | `N=13` | 递归构造/遍历二叉树，覆盖递归调用、表分配、GC 与 `collectgarbage("collect")` | `32767 163830` |
| `nsieve.lua` | `N=7` | 素数筛，覆盖嵌套数值 for 循环与布尔数组写入 | `98610` |

运行方式（在仓库根目录，先构建 release 二进制）：

```bash
cargo build --release

./target/release/lua514rs bench/spectral-norm.lua
./target/release/lua514rs bench/spectral-norm.lua 200   # 可选：覆盖 N

# 使用官方 LuaJIT（若已安装）
luajit bench/spectral-norm.lua
luajit bench/spectral-norm.lua 200
```

## 3. 密集微基准（microA–E / callbench）

这些脚本用于跟踪 JIT 的调用、返回值和数值缓存路径，不替代六项官方基准：

| 脚本 | 内容 | 用途 | 当前记录输出 |
|---|---|---|---|
| `microA.lua` | 5M 次 `s = s + A(i, i)`，`A` 为纯算术函数 | 纯数值函数调用、内联与返回值累加 | `0.44065941997755` |
| `microB.lua` | 5M 次 `s = s + B(i, i)`，`B(i,j)=i+j` | 简单函数调用返回与累加 | `25000005000000` |
| `microC.lua` | 5M 次内联算术循环（无调用） | 纯算术循环与 XMM 缓存 | `0.44065941997755` |
| `microD.lua` | 5M 次 `s = s + i` | 最简数值 for 循环开销 | `12500002500000` |
| `microE.lua` | 5M 次 `x = B(i, i)`（不累加） | 调用返回值写入/覆盖路径 | `10000000` |
| `callbench.lua` | 10M 次 `s = f(i)`，`f(x)=x+1` | 高频小函数调用路径 | `10000001` |

运行方式与官方基准相同：

```bash
./target/release/lua514rs bench/microA.lua
./target/release/lua514rs bench/callbench.lua
luajit bench/callbench.lua   # 官方 LuaJIT 对照
```

`bench/results/same_run.json` 中保留了这些微基准某一轮的同轮历史耗时（包括当时调用密集项仍慢于官方 LuaJIT 的记录）。当前源码仍在持续优化密集微基准/调用路径，**这些历史数据仅作记录，不应作为最终结论**。

`probe*.lua` 是开发过程中的小型诊断探针（例如循环条件、算术、递归表分配与 GC 检查），不参与正式基准统计。

## 4. 串行测量注意事项

- **严格串行**：一次只运行一个基准进程；不要并行启动多个基准，避免 CPU 频率、缓存和内存带宽互相干扰。
- **交替顺序**：对比 `lua514rs` 与官方 LuaJIT 时，同一基准交替启动两个独立进程，避免某一实现连续运行带来的状态偏置。
- **多轮取最小值**：建议每项至少 3 轮取最小值；计时使用高精度单调时钟（arena 脚本使用 Node `spawnSync` + `process.hrtime.bigint()`，包含进程启动开销）。
- **同一环境同一轮**：只在同一台机器、同一轮受控测量中比较 rs/lj 比值；不同机器、不同轮次或不同参数规模的数据不要直接混排。
- **校验输出**：只统计 stdout 与预期字符串严格一致的运行；失败/超时运行不得计入最小值。
- **噪声意识**：同机多次运行通常有 ±1–3% 波动；差异在约 ±5% 内应视为同档。
- 当前同轮结果与六项基准输出校验见 [`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md) 和 [`results/same_run.json`](results/same_run.json)。

## 5. 火焰图目录

[`flamegraphs/`](flamegraphs/) 保存 2026-12-24 采集的 perf 火焰图历史快照：

- `combined-all-benches.{folded,svg,png}`：6 项基准合并图；
- `<bench>.{folded,svg,png}`：各项单项火焰图；
- `README.md`：采集环境、历史热点摘要与复现命令。

说明：

- 采集时使用 `LUA514RS_PERFMAP=1` 将 JIT/leaf 符号写入 `/tmp/perf-<pid>.map`，配合 `perf record -e cycles:u -F 999 --call-graph dwarf,16384` 解析 JIT 帧。
- 原始 `perf.data` 体积较大未保留，可按 [`flamegraphs/README.md`](flamegraphs/README.md) 中的命令重新采集。
- **这些火焰图是历史快照，未按最终第十轮二进制重新生成**；热点摘要描述的是当时状态，最新性能与 GC 变化见 [`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md) 与 [`../docs/LUAJIT_ARENA_REPORT.md`](../docs/LUAJIT_ARENA_REPORT.md) 第 7/8 节。

## 6. 回归测试

`tests/` 下的 10 个对抗/回归测试及 JIT vs NOJIT 对比命令见 [`tests/README.md`](tests/README.md)。
