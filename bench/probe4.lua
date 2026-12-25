local function B(d) if d>0 then d=d-1 local l=B(d) local r=B(d) return {l,r} else return {} end end
print("A", type(B))
local function I(t) if t[1] then return 1+I(t[1])+I(t[2]) else return 1 end end
print("B", type(B), type(I))
local N = tonumber(arg and arg[1]) or 13
print("C", type(B), type(I), N, arg and arg[1])
local maxdepth = N
local minDepth = 4
local stretchdepth = maxdepth + 1
print("D", type(B), type(I), N, stretchdepth)
local stretchtree = B(stretchdepth)
print("E", type(B), type(I), type(stretchtree))
local check = I(stretchtree)
print("F", type(B), type(I), check)
local longlived = {}
print("G", type(B), type(I), check)
collectgarbage("collect")
print("H", type(B), type(I), check)
