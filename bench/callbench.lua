local function f(x) return x+1 end
local s=0
for i=1,10000000 do s=f(i) end
print(s)
