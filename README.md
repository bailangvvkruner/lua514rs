# lua514rs

`lua514rs` 是一个以严格 Lua 5.1.4 语义为目标的 Rust 实现，包含寄存器字节码 VM、自研 x64 方法 JIT、NaN-boxing、自研分配器与标记-清除 GC，面向 LuaJIT 级性能。项目为纯 Rust 实现，不依赖 C/LLVM 运行时。

> 当前状态：6 项官方基准在同轮串行对比中总计 **1880.5 ms**，官方 LuaJIT 为 **1972.7 ms**（约 **0.95x**，几何平均 **0.958x**）；但标准库覆盖和部分边界语义仍有一致性缺口，详见下文“已知限制/一致性状态”。

## 核心特性

- **Lua 5.1.4 语义目标**：数字统一为 IEEE-754 double；`__gc` 终结器错误不向调用方传播；独立运行模式提供 `arg` 表；支持 `module()`、shebang 脚本等。
- **NaN-boxing 值表示**：64 位 `Value`，普通数值直接使用原始 IEEE-754 位型，`nil`/布尔/表/字符串/函数/userdata/thread 使用高位标签编码，指针存放在低位。
- **寄存器字节码 VM**：32 位定长指令（6 位 opcode + 8 位 A + 9 位 B + 9 位 C），显式调用帧、连续值栈、开放/关闭 upvalue、元方法回退与保护调用。
- **自研 x64 方法 JIT**：整函数（proto）编译为 x64 机器码；带运行时类型/范围 guard、精确 deopt 回解释器、Rust slow helper、纯数值叶函数 ABI 与内联；包含循环 phi、XMM 寄存器缓存、表/数组提升、整型索引钉位、CSE 等优化。
- **自研内存管理**：全局 `PoolAlloc` 尺寸类空闲链表 + 约 64 KB 块分配；GC 使用稠密 slot 数组和 bitmap 标记，sweep 只遍历死亡位，死亡表进入 `table_pool` 复用。
- **标准库与模式匹配**：实现 base、string、table、math、io、os、debug、package、coroutine 库；`string.find/match/gmatch/gsub` 使用自研 Lua 5.1 模式匹配引擎。
- **基准、回归与火焰图**：仓库包含 6 项官方基准、microA–E / callbench 密集微基准、10 个对抗/回归测试以及 perf 火焰图快照和复现说明。

## 目录结构

```text
lua514rs/
├── Cargo.toml
├── LICENSE
├── README.md
├── .gitignore
├── src/
│   ├── main.rs        # CLI 入口、arg 表、shebang、-e/-v/-i、REPL、run_chunk_named
│   ├── value.rs       # 64 位 NaN-boxing Value、标签、数值/对象编码、相等与哈希
│   ├── opcode.rs      # 32 位寄存器字节码指令编码/解码与 Op 枚举
│   ├── compiler.rs    # 词法分析、递归下降/Pratt 表达式解析、寄存器字节码生成
│   ├── pattern.rs     # Lua 5.1 字符串模式匹配引擎（find/match/gmatch/gsub）
│   ├── vm.rs          # 寄存器字节码解释器、调用帧、栈/upvalue、元方法、错误与保护调用
│   ├── jit.rs         # x64 汇编器、方法 JIT 编译、类型/活跃性/循环分析、XmmCache、slow helper
│   ├── object.rs      # GC 头与堆对象：Table/LuaString/Closure/Proto/UpVal/UserData/Thread
│   ├── state.rs       # VM 状态、对象槽、字符串驻留、根集合、bitmap 标记-清除 GC、table_pool
│   ├── poolalloc.rs   # 全局 PoolAlloc：小对象尺寸类空闲链表与 64 KB 块分配
│   ├── stdlib.rs      # base/string/table/math/io/os/debug/package/coroutine 标准库
│   └── api.rs         # 面向标准库的栈式 C API 模拟
├── bench/
│   ├── README.md      # 基准与微基准说明
│   ├── spectral-norm.lua / n-body.lua / mandelbrot.lua
│   ├── fannkuch-redux.lua / binary-trees.lua / nsieve.lua
│   ├── microA.lua ... microE.lua / callbench.lua
│   ├── probe*.lua     # 调试探针脚本
│   ├── results/same_run.json
│   ├── tests/         # 10 个对抗/回归测试及说明
│   └── flamegraphs/   # 历史 perf 火焰图快照（folded/svg/png）与说明
└── docs/
    ├── ARCHITECTURE.md
    ├── PERFORMANCE.md
    └── LUAJIT_ARENA_REPORT.md
```

### 各源码模块职责

| 模块 | 职责 |
|---|---|
| `src/vm.rs` | 解释器主循环与 `CallFrame` 管理；实现 Lua 5.1 调用/返回/多返回值、栈扩容与开放 upvalue 重定位/关闭、元方法分派、算术/比较/连接/长度运算、错误展开与保护调用；在函数帧入口调用 JIT，并在指令间检查自动 GC 与 debug hook。 |
| `src/compiler.rs` | 手写词法分析器、语句递归下降与表达式 Pratt 解析器；生成 `Proto` 与寄存器字节码，处理局部变量/upvalue、数值 for、泛型 for、表构造、闭包、变参、赋值左值合并等。 |
| `src/pattern.rs` | 与 VM 解耦的纯字节切片模式匹配器，实现 Lua 5.1 的字符类、`%b`、`%f`、捕获、`%1..%9` 回引用、量词 `* + - ?`、锚点 `^ $` 等语义。 |
| `src/jit.rs` | 自研 x64 汇编器与整 proto 方法 JIT：类型/调用/活跃性分析、循环信息识别、`XmmCache` 寄存器缓存、表/数组快路径、循环优化、deopt、Rust slow helper、独立纯数值叶函数编译及 perf 符号注册。 |
| `src/object.rs` | 定义 `GcHeader`/`GcKind` 及所有堆对象；`Table` 采用固定布局（内联 2 个数组元素、数组指针/长度/容量、`zero_val`、元表、开放寻址哈希、shape 指纹），其偏移被 JIT 直接依赖。 |
| `src/state.rs` | 持有 GC 对象槽数组、空闲槽、对象类型数组、驻留字符串表、根集合、全局/注册表、主线程与当前线程、终结器队列、`table_pool`、hook 状态；实现 bitmap 标记-清除 GC 与 `__gc` 终结器语义。 |
| `src/poolalloc.rs` | 全局分配器：对 ≤512 字节且对齐 ≤16 的分配按 16 字节步长分 32 个尺寸类，维护空闲链表和约 64 KB 块；大对象/高对齐回退系统分配器。 |
| `src/value.rs` | NaN-boxing 值编码：标签范围、对象指针提取、数值判定、`nil`/布尔常量、值相等、表键相等与哈希、类型名等。 |
| `src/stdlib.rs` | 打开并注册标准库；以 `api.rs` 的栈式接口实现各库函数，包括 `collectgarbage` 的 `collect/count/stop/restart/isrunning` 等选项。 |
| `src/api.rs` | 模拟 PUC 5.1 C API 的栈窗口（`api_get/push/top/call/pcall/...`），供标准库函数读写参数与返回值。 |
| `src/main.rs` | 解析命令行（脚本、`-e`、`-v/--version`、`-i`）、去除 shebang、构造 `arg` 表、错误输出、REPL 与 `run_chunk_named`。 |

## 构建与运行

需要 Rust 工具链（`Cargo.toml` 使用 edition 2021）：

```bash
cargo build --release

./target/release/lua514rs script.lua
./target/release/lua514rs -e 'print(_VERSION)'
./target/release/lua514rs -v
./target/release/lua514rs -i
```

运行脚本时，脚本路径之后的参数会写入全局 `arg` 表（`arg[0]` 为脚本名）；基准脚本通过 `arg[1]` 接收可选规模参数。也可以运行 Rust 单元测试：

```bash
cargo test
```

### 调试环境变量

以下环境变量均来自 `src/` 中的实际读取点：

| 环境变量 | 作用 |
|---|---|
| `LUA514RS_NOJIT=1` | 禁用 JIT，所有函数仅走解释器（用于 JIT/NOJIT 输出对比）。 |
| `LUA514RS_JITDUMP=1` | 将编译生成的 JIT 机器码以十六进制输出到 stderr。 |
| `LUA514RS_CDBG=1` | 输出 JIT 编译分析调试信息（循环识别/拒绝原因、`GEN`/`OPTNUM`/`CDBG`/`CSEDBG` 等）。 |
| `LUA514RS_FDBG=1` | 输出分支融合、JIT deopt 与 JIT 错误调试信息。 |
| `LUA514RS_LMAP=1` | 输出 JIT 中 `pc*` 标签的机器码偏移映射。 |
| `LUA514RS_PERFMAP=1` | 向 `/tmp/perf-<pid>.map` 写入 `lua514rs_jit_*` / `lua514rs_leaf_*` 符号区间，供 perf/flamegraph 解析 JIT 帧。 |
| `LUA514RS_DUMP=1` | 运行 chunk 前将字节码反汇编输出到 stderr。 |
| `LUA514RS_NOGC=1` | 禁用自动 GC 触发（显式 `collectgarbage("collect")` 仍会执行）。 |
| `LUA514RS_GCTRACE=1` | 在 GC 前后打印对象计数等跟踪信息。 |

## 基准测试结果

以下为当前已交付的六项官方基准在**同一轮**中 `lua514rs` 与官方 LuaJIT 的串行对比结果，数据来自 [`bench/results/same_run.json`](bench/results/same_run.json)：

| 基准 | lua514rs (ms) | 官方 LuaJIT (ms) | 比值 (rs/lj) | 输出 |
|---|---:|---:|---:|---|
| spectral-norm | 171.7 | 175.2 | 0.98x | `0.361967397` |
| n-body | 116.6 | 132.1 | 0.88x | `-0.169075164 -0.169092782` |
| mandelbrot | 211.8 | 213.7 | 0.99x | `571628` |
| fannkuch-redux | 773.0 | 830.1 | 0.93x | `38 73196` |
| binary-trees | 457.1 | 471.0 | 0.97x | `32767 163830` |
| nsieve | 150.3 | 150.6 | 1.00x（约 0.998x） | `98610` |
| **合计** | **1880.5** | **1972.7** | **0.95x（几何平均 0.958x）** | — |

**测量方法与噪声说明**：

- 宿主机环境（arena 报告记录的测试环境）：Debian 12、2 核 Intel Celeron 3965U、8 GB RAM。
- 使用 Node `spawnSync` 启动独立进程，计时使用 `process.hrtime.bigint()`（包含进程启动开销）。
- `lua514rs` 与官方 LuaJIT **交替启动进程**、**严格串行**执行，每个基准跑 **3 轮取最小值**；不与其他基准或进程并行。
- 每项输出必须与预期字符串严格一致才计入有效结果。
- 运行噪声约 ±1–3%，单项差异在约 ±5% 内应视为同档；`nsieve`、`mandelbrot`、`spectral-norm` 等与官方差距已在噪声范围内，不宜解读为稳定大幅领先。
- 仓库还包含 `bench/micro*.lua` 与 `bench/callbench.lua` 密集微基准脚本；`same_run.json` 中保留了它们的同轮历史数据，但当前源码仍在持续优化密集调用/微基准路径，**不应把这些旧微基准慢数据当作最终结论**。详细测量、输出校验、火焰图热点与历史优化里程碑见 [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md) 和 [`bench/README.md`](bench/README.md)。

## 测试与回归

`bench/tests/` 下包含 10 个对抗/回归测试，覆盖 JIT guard/deopt、元表与表结构变化、NaN/大整数键、整型钉位 GPR 循环、常量键 CSE、动态步长 for 循环等边界：

- `adv1.lua`、`adv2.lua`、`adv3.lua`
- `adv_52.lua`、`adv_bigkey.lua`、`adv_gpr.lua`
- `adv_mtloop.lua`、`adv_nilmeta.lua`、`adv_rkcse.lua`
- `steptest.lua`

每个测试的详细作用见 [`bench/tests/README.md`](bench/tests/README.md)。JIT 与 NOJIT 的输出对比方法（`LUA514RS_NOJIT=1`，并将 `0x...` 地址归一化后 `diff`）：

```bash
cd /path/to/lua514rs
norm() { sed -E 's/0x[0-9a-fA-F]+/0xADDR/g'; }
for t in bench/tests/*.lua; do
  echo "== $t =="
  ./target/release/lua514rs "$t" > /tmp/lua514rs.jit.out
  LUA514RS_NOJIT=1 ./target/release/lua514rs "$t" > /tmp/lua514rs.nojit.out
  diff -u <(norm < /tmp/lua514rs.nojit.out) <(norm < /tmp/lua514rs.jit.out)
done
```

注意：Lua 5.1 中 `collectgarbage()` 必须带选项参数（如 `collectgarbage("collect")`），空参数调用会报错。

## 已知限制 / 一致性状态

当前实现**尚不能宣称完整 PUC Lua 5.1.4 一致性**，已确认的限制包括：

- 尚未实现 `newproxy`、`gcinfo`、`string.dump` / `undump`（二进制 chunk 反序列化）。
- 不支持 LuaJIT 3 语法扩展（如 `|`、`::`、`~`、复合赋值、短函数等）。
- `coroutine.yield` 在 `lua514rs` 中当前存在缺陷，会报 `attempt to yield from outside a coroutine`。
- `table.sort` 使用自定义比较器时，在 `table.insert` + `table.remove` 之后可能报 `attempt to compare nil with number`。
- 顶层脚本寄存器数 >255 可能误编译（字节码寄存器字段宽度有限）。
- `debug` 库仅部分实现（部分 upvalue/local/debug 函数为 stub）；`package` 为最小实现；`collectgarbage` 的 `setpause`/`setstepmul` 仅返回占位值。
- 与官方 LuaJIT 的对照测试记录在 [`docs/LUAJIT_ARENA_REPORT.md`](docs/LUAJIT_ARENA_REPORT.md) 第 5、7 节：按 2026-12-23 的一致性增补，`lua5.1` 套件在 `all.lua` 的 `newproxy(true)` 处失败，`luajit2` 套件在测试运行器调用 `string.dump` 处失败，`luajit3` 套件因不支持 LuaJIT 3 语法为 0/11；即当时三套件为 **0/3**。
- 目前进度：六项基准输出已与 NOJIT 解释器及官方 LuaJIT 逐项一致，10 个回归测试用于持续检查 JIT/NOJIT 输出一致性；同轮性能已达到约 0.95x（几何平均 0.958x），密集调用微基准仍是后续优化方向。

## 文档与基准入口

- [架构说明](docs/ARCHITECTURE.md)
- [性能说明](docs/PERFORMANCE.md)
- [LuaJIT 生态基准与一致性对比报告](docs/LUAJIT_ARENA_REPORT.md)
- [基准与微基准说明](bench/README.md)
- [回归测试说明](bench/tests/README.md)
- [火焰图说明](bench/flamegraphs/README.md)
- [同轮基准原始数据](bench/results/same_run.json)

## 许可

本项目采用 MIT 许可证，版权年份 2026，版权人 `bailangvvkruner`。完整条款见 [`LICENSE`](LICENSE)。
