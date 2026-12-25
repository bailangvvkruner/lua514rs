local function BottomUpTree(depth)
  if depth > 0 then
    depth = depth - 1
    local left = BottomUpTree(depth)
    local right = BottomUpTree(depth)
    return { left, right }
  else
    return {}
  end
end
local function ItemCheck(tree)
  if tree[1] then
    return 1 + ItemCheck(tree[1]) + ItemCheck(tree[2])
  else
    return 1
  end
end
local N = tonumber(arg and arg[1]) or 13
local maxdepth = N
local minDepth = 4
local stretchdepth = maxdepth + 1
local stretchtree = BottomUpTree(stretchdepth)
local check = ItemCheck(stretchtree)
local longlived = {}
for depth = minDepth, maxdepth do
  local iterations = 2 ^ (maxdepth - depth + minDepth)
  local chk = 0
  for i = 1, iterations do
    longlived[i] = BottomUpTree(depth)
    chk = chk + ItemCheck(longlived[i])
  end
end
collectgarbage("collect")
local sum = 0
for i = 1, 10 do
  local t = BottomUpTree(N)
  sum = sum + ItemCheck(t)
end
print(check .. " " .. sum)
