local function trial(k, v) local t = {}; t[k] = v; return t[k] end
local s = 0
for r = 1, 300 do s = s + (trial(2^52, 52) or -1) end
print("trial 2^52:", s)
local t = {}
t[2^52] = 52
print("top interp-get after top set:", t[2^52])
for r = 1, 300 do local x = t[2^52] end
print("top after loop:", t[2^52])
local u = {}
for e = 50, 54 do u[2^e] = e end
print("u:", u[2^50], u[2^51], u[2^52], u[2^53], u[2^54])
