local function A(i, j) return 1 / ((i + j) * (i + j + 1) / 2 + i + 1) end
local s = 0
for i = 1, 5000000 do s = s + A(i, i) end
print(s)
