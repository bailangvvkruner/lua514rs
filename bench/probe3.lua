local function B(d) if d>0 then d=d-1 local l=B(d) local r=B(d) return {l,r} else return {} end end
local function I(t) if t[1] then return 1+I(t[1])+I(t[2]) else return 1 end end
local N = tonumber(arg and arg[1]) or 13
local maxdepth = N
local minDepth = 4
local stretchdepth = maxdepth + 1
local stretchtree = B(stretchdepth)
local check = I(stretchtree)
local longlived = {}
collectgarbage("collect")
local sum = 0
print("before", type(B), type(I), N, check)
for i = 1, 3 do
  local t = B(N)
  sum = sum + I(t)
end
print("after", type(B), check, sum)
