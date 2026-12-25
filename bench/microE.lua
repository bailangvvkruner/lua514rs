local x = 0
local function B(i, j) return i + j end
for i = 1, 5000000 do x = B(i, i) end
print(x)
