local function B(i, j) return i + j end
local s = 0
for i = 1, 5000000 do s = s + B(i, i) end
print(s)
