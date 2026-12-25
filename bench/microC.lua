local s = 0
for i = 1, 5000000 do s = s + 1 / ((i + i) * (i + i + 1) / 2 + i + 1) end
print(s)
