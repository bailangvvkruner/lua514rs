# lua514rs 架构说明

本文基于当前 `src/` 源码整理，说明 `lua514rs` 的值表示、解释器、编译器、模式匹配、JIT、GC/分配器、标准库与调试工具。文档只描述源码中实际存在的机制；性能数据与测量方法见 [`PERFORMANCE.md`](PERFORMANCE.md)，已知限制见根目录 [`README.md`](../README.md)。

## 1. 总体结构与模块边界

`lua514rs` 是单进程、单线程执行的 Lua 5.1.4 实现（coroutine 通过 OS 线程 + token 串行切换实现）。核心数据流为：

```text
源文件/字符串
  -> compiler.rs（词法/语法分析、字节码生成） -> Proto
  -> vm.rs（解释执行 CallFrame）
       └─ 帧入口调用 jit.rs::try_run_frame -> 编译/执行 x64 机器码
  -> object.rs / state.rs（堆对象、字符串驻留、GC）
  -> stdlib.rs / api.rs（标准库与栈式 API）
```

| 文件 | 主要职责 |
|---|---|
| `src/main.rs` | 命令行入口、shebang 处理、`arg` 表、`-e`/`-v`/`-i`/REPL、`run_chunk_named`。 |
| `src/value.rs` | 64 位 NaN-boxing `Value` 编码、标签与指针提取、数值/布尔判断、相等/表键哈希。 |
| `src/opcode.rs` | 32 位寄存器字节码格式、`Op` 枚举与编解码辅助函数。 |
| `src/compiler.rs` | 词法分析、递归下降语句解析 + Pratt 表达式解析、寄存器分配与字节码生成。 |
| `src/pattern.rs` | Lua 5.1 模式匹配引擎，被 `string.find/match/gmatch/gsub` 使用。 |
| `src/vm.rs` | 寄存器字节码解释器、调用帧/值栈、upvalue、元方法、错误与保护调用、JIT 入口、GC/hook 检查。 |
| `src/jit.rs` | x64 汇编器、整 proto 方法 JIT、类型/活跃性/循环分析、`XmmCache`、slow helper、数值叶函数、代码映射。 |
| `src/object.rs` | `GcHeader`/`GcKind`、`Table`、`LuaString`、闭包、`Proto`、`UpVal`、`UserData`、`Thread` 等堆对象。 |
| `src/state.rs` | `State`：对象槽数组、空闲槽、字符串驻留、根集合、GC 标记/清扫、终结器、`table_pool`、hook 状态。 |
| `src/poolalloc.rs` | 全局 `PoolAlloc`：小对象尺寸类空闲链表 + 约 64 KB 块分配。 |
| `src/stdlib.rs` | base/string/table/math/io/os/debug/package/coroutine 标准库实现。 |
| `src/api.rs` | 面向标准库的栈式 C API 模拟（参数窗口、push/pop、call/pcall、table 操作等）。 |

## 2. 值表示与 NaN-boxing

`value.rs` 使用 64 位 `Value = u64`：

- **普通数值**：直接存储 IEEE-754 double 的原始位型。`is_tagged()` 只在正 quiet-NaN 高 16 位区间 `0x7ff9..=0x7fff` 判定为带标签值，因此普通算术产生的 NaN（包括负 NaN、`0x7ff8...` 规范 NaN）仍被视为数值，JIT 写入数值时无需做 NaN 规范化。
- **带标签值**：高 16 位位于 `0x7ff9..=0x7fff`，标签占用高位部分：
  - `TAG_NAN = 0`（规范 NaN 数值）
  - `TAG_NIL = 1`、`TAG_FALSE = 2`、`TAG_TRUE = 3`
  - `TAG_TABLE = 4`、`TAG_STRING = 5`、`TAG_FUNCTION = 6`、`TAG_USERDATA = 7`、`TAG_THREAD = 8`
  - `TAG_THREAD` 使用 `0x7fff` 加 bit 47 标记，与 userdata 区分。
- **对象指针**：放在低 47 位（`PTR_MASK = 0x0000_7fff_ffff_ffff`），适配 Linux x86-64 用户态地址。`make_table`/`make_string`/`make_function`/`make_userdata`/`make_thread` 将对象指针编码为对应标签值。
- **相等与哈希**：数值按 double 比较（`NaN != NaN`，`-0.0 == 0.0`）；字符串/对象按身份比较。表键哈希 `key_hash` 对 0 使用固定常量，对 ±2^53 内整数按整数值混合，对非整数/大数按位型混合；`key_eq` 对数值使用数值相等，保证 `-0.0` 与 `0.0` 为同一键。

## 3. 堆对象与表布局

所有 GC 对象以 `GcHeader` 开头：

```rust
pub struct GcHeader {
    pub aux: u64,   // Table: shape 指纹 + shape/meta 标志位
    pub slot: u32,  // State.gc_objs 中的稳定槽位
    pub kind: GcKind,
}
```

`GcKind` 包含 `Table`、`Str`、`Closure`、`CClosure`、`Proto`、`UpVal`、`UserData`、`Thread` 等。对象通过裸指针在 VM 内流转，生命周期由 `State` 的标记-清除 GC 管理。

### Table

`Table` 是固定布局对象（128 字节，JIT 直接依赖其字段偏移，见 `object.rs` 注释）：

- `header`（含 shape 指纹与标志）；
- `inline_arr: [Value; 2]`：前两个数组元素内联，`arr_ptr` 初始指向它；
- `arr_ptr` / `arr_len` / `arr_cap`：稠密数组部分，索引 `1..=arr_len`；
- `metatable`：元表，`NIL` 表示无元表；
- `zero_val`：数值键 `0` / `-0.0` 的专用槽；
- `hash_count` / `hash_tombstones` / `hash_keys` / `hash_vals`：开放寻址哈希部分，容量为 2 的幂，线性探测，使用 `EMPTY`/`DELETED` 哨兵和 tombstone 删除。

数组在超过容量时倍增；表被 GC 回收进 `table_pool` 后复用时会保留至多 128 容量的数组缓冲，较大的数组和哈希缓冲会被释放/清空。`header.aux` 中保存 shape 布局指纹和 `SHAPE_FLAG`/`META_FLAG`：JIT 使用 shape 校验静态字段槽位缓存，并检查 `META_FLAG` 判断是否存在元表。

### 其他对象

- **`LuaString`**：头部后紧跟字节内容（flexible tail），`State.interned` 以 `HashMap<Vec<u8>, *mut LuaString>` 驻留字符串；GC 时驻留表按标记结果保留存活字符串（弱引用语义）。
- **`LuaClosure` / `CClosure`**：Lua 闭包指向 `Proto` 与 `Vec<*mut UpVal>`；C 闭包保存 Rust `CFunction` 与 upvalue 值。
- **`Proto`**：字节码 `code`、常量、子 `protos`、`upvals_info`、行号、参数/栈信息，以及 JIT 缓存字段（`jit_fn`、`jit_fn_fast`、`jit_clean`、`jit_cache`、`jit_numeric`、`jit_numeric_raw` 等）。
- **`UpVal`**：开放 upvalue 指向线程栈槽，关闭后指向自身 `closed_value`；`Thread.open_head` 维护开放 upvalue 链。
- **`UserData`**：头部 + 内联 payload 字节，`env` 字段保存元表。
- **`Thread`**：独立 `Vec<Value>` 栈、`CallFrame` 调试信息、开放 upvalue 链、错误处理函数，以及 `CoSync`（`Mutex` + 条件变量）用于 coroutine 的 token 交接。

## 4. 编译器与字节码

### 4.1 指令格式

`opcode.rs` 中每条指令为 32 位：

```text
bits 0..6    opcode (6 bit)
bits 6..14   A (8 bit)
bits 14..23  B (9 bit)
bits 23..32  C (9 bit)
```

提供 `encode`、`encode_ax`、`encode_sbx`、`opcode/a/b/c/sbx` 等解码函数；`RK_FLAG = 1 << 8` 用于区分 RK 操作数中的常量索引（`k_index`）与寄存器。`Op` 包含 PUC 5.1 风格指令（`Move/LoadK/LoadBool/LoadNil/GetUpVal/GetGlobal/GetTable/SetGlobal/SetUpVal/...`、算术、比较、`Call/TailCall/Return`、`ForPrep/ForLoop/TForLoop/Closure/Close/NewTable/Vararg`），并包含为性能/内部实现扩展的指令，例如 `GetTableRK`、`SetTableRK`、`ForLoopStep1`、`Spread`、位运算兼容指令等。

### 4.2 词法/语法与代码生成

`compiler.rs`：

- `Lexer` 手写扫描标识符、数字、短/长字符串、注释（含长注释 `--[=[...]=]`）、shebang 由 `main.rs::strip_shebang` 在入口去除；字符串转义、十进制转义检查等。
- `Parser` 使用递归下降解析语句，表达式使用 Pratt/优先级爬升（`expr_bp`/`peek_binop`）处理二元/一元运算、后缀调用/索引/字段、表构造、函数表达式、`if/while/repeat/for/function/local/return/break` 等。
- 作用域模型：局部变量映射到寄存器（`FuncBuilderState.locals`），upvalue 通过 `resolve_upvalue` 解析并记录 `UpValInfo`；子函数编译为独立 `Proto` 并登记到父 `Proto.protos`。
- 数值 `for` 使用专用布局 `[init, limit, step, index, var]` 与 `ForPrep`/`ForLoop`（步长恒为 1 时可能生成 `ForLoopStep1`）；泛型 `for` 使用 `TForCall`/`TForLoop`。
- 编译期优化：常量去重（`add_const`）、左值结果合并（`ExprRes` 的 `get_pc/write_pc` 允许直接改写生产者指令的 A 字段、擦除中间读指令）、多返回值展开（`expand_multi`/`materialize_contig`）等。
- 当前已知限制：寄存器字段为 8 位（A）且栈槽上限受指令编码约束，顶层脚本寄存器数 >255 时可能误编译，见根目录 README。

### 4.3 模式匹配

`pattern.rs` 是独立于 VM 的纯函数实现：

- 支持字符类 `%a %c %d %l %p %s %u %w %x` 及大写补集、集合 `[...]`（范围/否定）、`.`、`%bXY` 平衡匹配、`%f[set]` frontier、`%1..%9` 回引用、捕获组（包括位置捕获 `()`）、锚点 `^`/`$`、量词 `* + - ?`（贪婪/惰性）。
- `compile` 将模式解析为 `PNode` 树，`find`/`match_here` 执行匹配并返回捕获区间；`stdlib.rs` 的 `string.find/match/gmatch/gsub` 调用该引擎。

## 5. 字节码 VM 与运行时

`vm.rs` 的核心是 `run_loop`：

- 每个 Lua 线程拥有一个连续的 `Vec<Value>` 栈；`CallFrame` 记录 `base`、`pc`、`proto`、`closure`、返回结果数量、调用者槽位、`top`、`max_stack` 等。
- `Call` 遵循 PUC 5.1 的 A/B/C 语义：函数在 `R[A]`，参数在 `R[A+1..]`，结果写回 `R[A..]`；`B=0`/`C=0` 表示使用/返回可变数量值。`finish_frame` 将返回值写回调用者并截断栈。
- 栈扩容通过 `reserve_stack`/`grow_stack` 完成；开放 upvalue 指向栈槽，扩容时 `relocate_upvals` 修正指针，`close_upvalues` 在离开作用域/调用返回时关闭并移出开放链。
- 元方法分派：`table_index`/`table_newindex` 支持 `__index`/`__newindex` 链（最长 100 层，防循环）；算术、比较、连接、长度、调用分别查找 `__add/__sub/...`、`__eq/__lt/__le`、`__concat`、`__len`、`__call` 等；`arith_op` 等在 slow path 处理字符串数字强制转换与元方法。
- 错误处理：解释器返回 `Result<_, Value>`，`protected_call`/`pcall`/`xpcall` 捕获错误对象；`__gc` 终结器错误在 `State::call_finalizer` 中被吞掉并存入 `gc_error_sink`，符合 Lua 5.1.4 语义。
- 帧入口：当 `frames[fi].pc == 0 && !jit_done` 时调用 `jit::try_run_frame`。JIT 返回 `Returned` 则完成帧返回，`Deopt` 则从指定 pc 继续解释执行，`Error` 向上传播。
- 每条解释器指令后检查 `st.gc_pending && st.gc_enabled && !st.in_gc`，满足时执行 GC；同时递减/触发 debug hook 计数。
- 协程：`stdlib.rs` 的 `co_resume` 为每个 coroutine 启动 OS 线程，通过 `CoSync` 的 `Mutex`/`Condvar` 进行 token 交接，保证任意时刻只有一个线程执行 Lua 代码。当前 `coroutine.yield` 存在已知缺陷（见 README）。

## 6. JIT 编译流程

`jit.rs` 实现的是**整函数（proto）方法 JIT**，不是 trace JIT：

1. **触发**：`vm.rs` 在函数帧第一次从 pc=0 进入时调用 `jit::try_run_frame`（`CallFrame.jit_done` 保证每个帧只尝试一次；同一 `Proto` 的编译结果缓存在 `Proto.jit_fn` 中）。`LUA514RS_NOJIT=1` 会直接返回 deopt，完全禁用 JIT。
2. **观测参数与编译**：`try_run_frame` 收集当前帧前 `param_count` 个实参值，调用 `get_or_compile(proto, observed, closure)`；`compile_proto` 基于字节码、实参类型和闭包 upvalue 信息生成机器码。
3. **汇编器**：`Asm` 是自研 x64 机器码发射器，维护 `buf`、标签 `labels`、重定位 `fixups`；支持 GPR/XMM 指令、`movabs`、SIB 内存寻址、条件跳转、`align`/`pad_bytes` 多字节 NOP 对齐（循环头 32/64 字节对齐）等。
4. **代码装载**：`alloc_region` 用 `mmap` 分配可执行区域（当前映射为 RWX），复制机器码；`LUA514RS_PERFMAP=1` 时向 `/tmp/perf-<pid>.map` 注册 `lua514rs_jit_*`/`lua514rs_leaf_*` 符号。
5. **调用 ABI 与 `JitCtx`**：公开入口保存 callee-saved 寄存器（`RBX/R12/R13/R14/R15/RBP`），加载 `R14=QNAN_MASK`、`R15=PTR_MASK`，调用内部 `fast_entry`。`fast_entry` 约定 `R13=JitCtx*`、`RBP=cache_base`、`RBX=regs`、`R12=consts`。`JitCtx` 包含 `deopt_pc/ret_base/ret_count/error/err_val/regs/st/th/closure/frame_base/consts/env/cache_base/inv_arrays/inv_consts` 等字段。
6. **返回码**：JIT 函数返回 `0` 表示 deopt（回解释器指定 pc）、`1` 表示正常返回（结果在栈上）、`2` 表示 Lua 错误、`3` 表示入口 guard 失败（由调用方回退解释器）。
7. **deopt 与 clean 调用**：不支持的 opcode 或运行时 guard 失败会跳到 deopt stub，具体寄存器状态被写回栈并设置 `deopt_pc`，解释器从精确 pc 继续。若 proto 中没有 deopt stub，则标记 `jit_clean`；`jit_call` 对 clean Lua 闭包可以直接进入其原生 JIT 代码，避免解释器往返；被调函数中途 deopt 时通过 `resume_lua_frame` 在解释器继续。
8. **slow helper**：`jit_arith_slow`、`jit_cmp_slow`、`jit_get_field_str`、`jit_set_field_str`、`jit_get_table_raw`、`jit_set_table_raw`、`jit_get_table`、`jit_set_table`、`jit_new_table`、`jit_closure`、`jit_get_upval`、`jit_set_upval`、`jit_get_global`、`jit_set_global`、`jit_forprep_slow`、`jit_forloop_slow`、`jit_call`、`jit_call_resume_deopt` 等复用解释器的语义与元方法逻辑；helper 返回后调用 `safe_gc` 检查 GC。
9. **纯数值叶函数**：`compile_numeric_leaf` 为参数 ≤8、非变参、仅含数值运算/常量/返回的 proto 生成独立 ABI 的叶函数（`Proto.jit_numeric` 与未 guard 的 `jit_numeric_raw`）；调用点可在有空闲 XMM 槽时内联该叶函数，并对 `math.sqrt` 做专门内联。

### 类型分析、活跃性与调用预测

- `Ty` 分为 `Unknown/Num/Int/Table`；`analyze_types` 在 CFG 上做数据流不动点分析，`Int` 表示可证明在 ±2^53 内取整数值的 double。
- `compute_liveness` 计算每个 pc 的 live-in 位图，用于寄存器缓存回收、deopt 快照、循环 phi 选择等。
- `predict_call_kinds` 分析 upvalue 中的闭包/`math.sqrt`，识别可内联的纯数值叶调用与 sqrt 调用。
- `branch_fusion_target` 识别比较/测试与后续 `LoadBool/Move/Test/Jmp` 的融合模式；`opt_num_get` 识别字符串字段读取后直接进入数值运算的站点，允许乐观数值化并在不满足时 deopt。

## 7. XmmCache 与寄存器缓存

`XmmCache` 是 JIT 的 XMM 值缓存：

- 缓存槽使用 `XMM4..XMM15`（`CACHE_XMM[0..12]`），把栈寄存器映射到 XMM 槽并记录 `dirty`（是否需要写回栈）。
- `pending` 记录乐观数值字段读取尚未实际加载的地址位移；`pending_arr` 记录 `[base + idx*8]` 数组读取的延迟加载；在首次算术消费或需要物化时补发加载/存储。
- `pinned` 在循环中保留循环携带 phi 的 XMM 槽，避免中途 flush 后槽位被复用；`inv_xmm` 保存循环不变量数值寄存器，固定在 `XMM0..XMM3`（`inv_regs`）。
- 在调用、分支目标、deopt 或可能产生副作用的操作前，通过 `flush_cache_all` / `cache_snapshot` / `emit_cache_flush_snapshot` 将脏槽写回栈；需要恢复时通过 `emit_cache_reload_snapshot` 重载。`retain_live` 根据活跃性释放死寄存器槽。

## 8. 循环优化与表快路径

循环分析在 `compile_proto` 中通过 `compute_loop_cache_infos` 和 `LoopCacheInfo` 完成，源码中实际存在的机制包括：

- **循环携带 XMM phis**：对回边处 live-in 且被写的数值寄存器固定 XMM 槽；循环头对非数值/NaN 做 guard，不满足时 deopt；严格数值 `for` 循环把隐藏 index/可见循环变量纳入 phi，并把 limit/step 固定在循环内 XMM 槽，`ForLoop` 直接用 `addsd` 与有序比较更新，退出时写回快照。
- **`inv_regs` / `inv_xmm`**：把循环内只读的数值栈寄存器提升到 `XMM0..XMM3`；`leaf_pre_consts` 在循环头预载内联叶函数所需常量，`inv_consts` 保存在 `JitCtx` 中供重载。
- **`inv_arr`（原型不变量表数组提升）**：对当前 proto 中从未写入（除合格检查允许的受限表操作外）的表参数（最多两个），入口验证表 tag 与无元表（metatable 为 `NIL`）后将表指针保存到 `JitCtx.dbg1/dbg2`，数组指针/长度存入 `JitCtx.inv_arrays`；合格检查只允许受限操作（`LoadK` 以外的写表或可能改表的调用会被排除），helper 调用后通过 `emit_inv_arr_reload` 重载数组指针/长度。
- **`pin_int`（数值 for 索引钉位）**：对步长静态为 1.0 且索引已证明整型的数值 `for`，循环头检查 `|init|,|limit| < 2^52` 后将精确 i64 索引钉在 `RSI`；每次 `ForLoop` 只需 `add rsi,1`，数组键直接使用 GPR，所有可能调用 Rust helper 的慢路径按掩码保存/恢复被钉 GPR。
- **`int_pins` / `int_phis`（通用循环整型 phi 钉位）**：对一般 while/分支循环中带整型语义、按常量步进的 carried phi，在循环头做范围与整数性 guard 后钉进 `RSI`/`R11`（最多两个）；步进用 `add_imm`，比较用 `cmp r64,r64`，表键直接使用 GPR；helper 调用点按掩码保存/恢复。循环头 guard 合并了 NaN、整数性与范围检查（通过原始位型加倍比较 `|x|<2^52` 同时拒绝 NaN/Inf/带标签值）。
- **`int_for_var_step`**：变量步长整数数值 for 循环，将索引/步长/上限分别放在 `RSI/RDX/R8`。
- **`hoist_tbl`**：对只含数值运算与非字符串键表操作的简单循环，在循环头一次性校验单个表 tag（`0x7ffc`）与无元表（`META_FLAG` 位测试），把表指针留在 `R10`/`RSI`，循环体免去逐次表 guard。
- **`hoist_arr`**：在 `hoist_tbl` 基础上把单表数组指针/长度提升到 `R9/RDI`，循环体直接做数组边界检查与访问，冷路径延迟到循环外。
- **`for_arr`**：对“键为钉位循环索引、同时有 `GetTableRK` 与 `SetTableRK` 的两表数组循环”，循环头一次性校验两张表并把数组指针/长度提升到 `R9/RDI` 与 `R11/R8`；热路径直接 `cmp/jae + [arr+idx*8]`，数组增长/越界冷路径调用 `jit_set_table_raw` 后重载数组指针/长度与 phi 快照。
- **`shift_arr`**：识别原地左移拷贝循环 `t[i] = t[i+1]` 并走专门路径。
- **`swap_no_bounds` / `swap_high_gpr` / `int_pin_no_double` / `pre_cancel`**：对单调双键交换循环做无边界检查特化、高位键 GPR 复用、钉位 phi 的 double 副本省略、`k=x+1; j=k-1` 折叠为 `j=x` 等优化（仅在 header 失败时重建）。
- **内联叶调用提升**：`LoopHoist` 在循环头重新校验 upvalue 中的闭包身份，随后把循环内纯数值叶调用/`math.sqrt` 内联；`arg_srcs`/`arg_move_skip` 折叠参数搬运。
- **`NestedForInt`**：嵌套数值 for 循环中复用内层整型索引/数组指针。
- **`rk_cse` 与字段站点缓存**：对常量键 `GetTableRK` 做跨条件分支的 CSE（带运行时表指针守卫，raw/slow 路径清除表指针时回退完整读取，避免绕过 `__index` 副作用）；静态字符串字段访问站点在 `jit_cache` 前段保存上次命中的槽位与 shape，命中前校验 shape 与 key 原值；同一直线块中同表多个字段读取通过 `GroupFill` 共享一次 shape guard。
- **零键专用槽**：数值键 `0`/`-0.0` 走 `Table.zero_val`（JIT 偏移 56），解释器与 JIT 均直接访问，不再进入数组/哈希路径。
- **循环控制流优化**：`fast_hdr_entry` 快速循环入口、while 循环旋转（`rot_candidates`）、`phi_exit_targets` 省略退出快照、`CmpCold`/`HoistGetCold`/`HoistSetCold`/`CopyCold`/`ZeroEqCold` 延迟冷路径、`DeoptFlushPins` 在 deopt 时恢复被钉 GPR。
- **循环头对齐**：普通循环头按 32 字节、带 `hoist_tbl` 的循环头按 64 字节对齐，使用多字节 NOP 填充，减少布局抖动。

## 9. GC 与内存管理

### 9.1 对象槽与标记-清除

`State` 维护：

- `gc_objs: Vec<*mut u8>`：按稳定槽位保存对象指针；`gc_free_slots: Vec<u32>` 复用空槽；
- `gc_kinds: Vec<u8>`：与槽位并行的对象类型缓存，sweep 时无需解引用对象头；
- `gc_count`、`gc_next_collect`（初始 1024，回收后设为 `max(gc_count * 8, 65536)`）、`gc_enabled`、`gc_pending`、`in_gc`；
- `roots: Vec<Value>`、`registry`、`globals`、`main_thread`/`current`、`mt_userdata`/`mt_thread`、`last_error`、`hook_fn`、`gc_error_sink`、`to_be_finalized` 等根。

GC 流程（`collect_garbage_inner`）：

1. **标记**：分配 `Vec<u64>` bitmap（每槽 1 位）。从根集合出发，使用显式 worklist 遍历；`mark_ptr` 对浅层（depth < 32）直接递归/入队，深层改为 push 到 worklist；表数组反向遍历以配合 `PoolAlloc` 的逆序分配改善缓存局部性；闭包/Proto/UpVal/Thread/UserData 分别标记其引用。开放 upvalue 既可从线程 `open_head` 链访问，也单独收集 `uv_roots` 避免栈扩容期间漏标。
2. **终结器分离**：对未标记且带 `__gc` 元方法的 `UserData`，若尚未运行过终结器，则将其标记为存活（复活一个周期）并加入 `new_finalize`，同时标记其元表引用。
3. **弱驻留表清理**：在清除标记前，`interned.retain` 只保留已标记的字符串，使未被引用的字符串可被回收。
4. **清扫**：按 bitmap 的 64 位字遍历，只枚举死亡位（`!marks[wi]` 的 set bit），完全不触碰存活对象；死亡表进入 `table_pool`，其他对象由 `free_object` 释放；槽位回收到 `gc_free_slots`。清扫前预 reserve `table_pool` 与 `gc_free_slots` 以降低扩容开销。
5. **终结器执行**：清扫后对 `new_finalize` 中的 userdata 运行 `__gc`（通过 `protected_call`），错误被吞掉并记录到 `gc_error_sink`；`to_be_finalized` 在调用期间作为临时根。

自动 GC 由 `gc_link` 在对象数超过 `gc_next_collect` 时设置 `gc_pending`；解释器在每条指令后、JIT 在 slow helper 调用后检查并触发。`LUA514RS_NOGC=1` 禁用自动触发，`LUA514RS_GCTRACE=1` 打印 GC 前后计数。

### 9.2 `table_pool` 与 `PoolAlloc`

- **`table_pool`**：死亡表不立即 `Box::drop`，而是重置后放入 `table_pool`；`new_table_raw` 优先复用，保留容量 ≤128 的数组缓冲，清空哈希表并重置 shape/元表/`zero_val`。这降低了 `binary-trees` 等分配密集负载的 `malloc/free` 开销。
- **`PoolAlloc`**：作为 `#[global_allocator]` 使用。对大小 ≤512 字节且对齐 ≤16 的分配，按 16 字节步长映射到 32 个尺寸类；每类维护空闲链表与 bump 块。`refill` 通过系统分配器申请约 64 KB 块（最小 16 个块），把基址向上对齐到 64 字节，并从块内**逆序**分发，使后序树分配对应近似地址升序的 GC 标记遍历。`realloc` 在同一尺寸类内直接复用指针；超出尺寸类/对齐要求的分配回退 `System`。

## 10. 标准库与 API

`stdlib.rs::open_libs` 依次打开：

- **base**：`tostring/type/print/error/pcall/xpcall/select/unpack/pack/pairs/ipairs/next/rawequal/rawget/rawset/getmetatable/setmetatable/tonumber/collectgarbage/assert/dofile/loadstring/loadfile/require/module` 等；
- **string**：`len/sub/upper/lower/reverse/rep/byte/char/format/find/match/gsub/gmatch`，其中模式匹配由 `pattern.rs` 实现；
- **table**：`concat/insert/remove/maxn/sort`；
- **math**：基础数学函数、`random/randomseed`（xoshiro 风格实现，序列不保证与 PUC `rand()` 相同）、`min/max/fmod/modf/frexp/ldexp` 等；
- **io**：最小但可用的文件/标准输入输出接口（`open/close/flush/read/write/lines/type/tmpfile` 及文件对象方法）；
- **os**：`date/time/clock/exit/getenv/tmpname/remove/rename/execute/difftime/setlocale`；
- **debug**：部分实现（`getinfo/traceback/sethook/gethook/getregistry/getmetatable/setmetatable/getfenv/setfenv`），`getupvalue/setupvalue/upvalueid/upvaluejoin/setlocal/getlocal/debug` 当前为 `dbg_stub`；
- **package**：最小实现（`package.path/loaded/preload`、`require` 搜索与 `module`/`seeall`）；
- **coroutine**：`create/resume/yield/status/running/wrap`，基于 OS 线程与 `CoSync` token 交接；当前 `yield` 有已知缺陷。

`api.rs` 用 thread-local 的 API 窗口（`API_BASE`/`API_NARGS`）模拟 PUC 栈式 API，使标准库函数可按 1-based 索引读取参数、压入返回值；`api_call`/`api_pcall` 可回调 VM 中的 Lua 函数。

## 11. 调试与观测工具

- **环境变量**：`LUA514RS_NOJIT`、`LUA514RS_JITDUMP`、`LUA514RS_CDBG`、`LUA514RS_FDBG`、`LUA514RS_LMAP`、`LUA514RS_PERFMAP`、`LUA514RS_DUMP`、`LUA514RS_NOGC`、`LUA514RS_GCTRACE`，具体作用见根目录 README 表格。
- **字节码转储**：`LUA514RS_DUMP=1` 在 `run_chunk` 时调用 `vm::dump_proto`，递归打印每个 `Proto` 的 pc、`Op`、A/B/C/Bx/sBx。
- **JIT 调试**：`CDBG` 输出 `LOOPREJ/GEN/GENFUSED/OPTNUM/CDBG/CSEDBG` 等；`FDBG` 输出 `FUSE`、`JITDEOPT`、`JITERR`；`JITDUMP` 输出编译字节码十六进制；`LMAP` 输出 `pc*` 标签相对偏移。
- **perf 火焰图**：`LUA514RS_PERFMAP=1` 注册 JIT 与叶函数符号到 `/tmp/perf-<pid>.map`；仓库 `bench/flamegraphs/` 保存 2026-12-24 的历史火焰图快照（`.folded/.svg/.png`）与复现命令，说明见 [`bench/flamegraphs/README.md`](../bench/flamegraphs/README.md)。注意这些快照未按最终第十轮二进制重新采集，最新数据见 [`PERFORMANCE.md`](PERFORMANCE.md)。
- **性能与回归入口**：[`bench/README.md`](../bench/README.md)、[`bench/tests/README.md`](../bench/tests/README.md)。

## 12. 已知边界

`lua514rs` 当前仍有标准库与边界语义缺口（`newproxy`、`gcinfo`、`string.dump`/`undump`、LuaJIT 3 语法、`coroutine.yield` 缺陷、`table.sort` 比较器在 `insert/remove` 后的边界问题、顶层脚本寄存器 >255 可能误编译等），以及尚未完整通过 PUC Lua 5.1 / LuaJIT 2 / LuaJIT 3 测试套件。详见根目录 [`README.md`](../README.md) 和 [`LUAJIT_ARENA_REPORT.md`](LUAJIT_ARENA_REPORT.md)。
