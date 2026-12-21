local M = {}

-- Keyboard spellings of complete toneless syllables (including syllabic nasals).
local syllables = {}
local prefixes = {}
for syllable in ([[
a ai an ang ao e ei en eng er o ou m n ng hm hng
ba bai ban bang bao bei ben beng bi bian biao bie bin bing bo bu
pa pai pan pang pao pei pen peng pi pian piao pie pin ping po pou pu
ma mai man mang mao me mei men meng mi mian miao mie min ming miu mo mou mu
fa fan fang fei fen feng fiao fo fou fu
da dai dan dang dao de dei den deng di dia dian diao die ding diu dong dou du duan dui dun duo
ta tai tan tang tao te tei teng ti tian tiao tie ting tong tou tu tuan tui tun tuo
na nai nan nang nao ne nei nen neng ni nian niang niao nie nin ning niu nong nou nu nuan nuo nun nv nve nue
la lai lan lang lao le lei leng lia li lian liang liao lie lin ling liu lo long lou lu luan lun luo lv lve lue
ga gai gan gang gao ge gei gen geng gong gou gu gua guai guan guang gui gun guo
ka kai kan kang kao ke kei ken keng kong kou ku kua kuai kuan kuang kui kun kuo
ha hai han hang hao he hei hen heng hong hou hu hua huai huan huang hui hun huo
ji jia jian jiang jiao jie jin jing jiong jiu ju juan jue jun
qi qia qian qiang qiao qie qin qing qiong qiu qu quan que qun
xi xia xian xiang xiao xie xin xing xiong xiu xu xuan xue xun
zha zhai zhan zhang zhao zhe zhei zhen zheng zhi zhong zhou zhu zhua zhuai zhuan zhuang zhui zhun zhuo
cha chai chan chang chao che chen cheng chi chong chou chu chua chuai chuan chuang chui chun chuo
sha shai shan shang shao she shei shen sheng shi shou shu shua shuai shuan shuang shui shun shuo
ran rang rao re ren reng ri rong rou ru rua ruan rui run ruo
za zai zan zang zao ze zei zen zeng zi zong zou zu zuan zui zun zuo
ca cai can cang cao ce cen ceng ci cong cou cu cuan cui cun cuo
sa sai san sang sao se sen seng si song sou su suan sui sun suo
ya yan yang yao ye yi yin ying yo yong you yu yuan yue yun
wa wai wan wang wei wen weng wo wu
]]):gmatch("%S+") do
  syllables[syllable] = true
  for k = 1, #syllable - 1 do
    prefixes[syllable:sub(1, k)] = true
  end
end

local function segment_full(s)
  local count, furthest = { [0] = 0 }, 0
  for pos = 0, #s - 1 do
    if count[pos] then
      for last = pos + 1, math.min(pos + 6, #s) do
        if syllables[s:sub(pos + 1, last)] then
          count[last] = math.min(count[last] or math.huge, count[pos] + 1)
          furthest = math.max(furthest, last)
        end
      end
    end
  end
  return count[#s] ~= nil, count[furthest], furthest + 1
end

local neighbors = {
  q="wa", w="eqas", e="wrsd", r="etdf", t="ryfg", y="tugh", u="yihj", i="uojk", o="iplk", p="ol",
  a="sqwz", s="dawexz", d="sferxc", f="dgrtcv", g="fhtyvb", h="gjyubn", j="hkuinm", k="jliom", l="kop",
  z="asx", x="zcsd", c="xvdf", v="cbfg", b="vngh", n="bmhj", m="njk",
}

local function repairs(input, full_ok, bad_pos)
  local result, seen = {}, { [input] = true }
  local function add(fixed, tier)
    if seen[fixed] then return end
    seen[fixed] = true
    local ok, count = segment_full(fixed)
    if ok then
      result[#result + 1] = { fixed = fixed, tier = tier, count = count, order = #result + 1 }
    end
  end
  for i = 1, #input - 1 do
    add(input:sub(1,i-1) .. input:sub(i+1,i+1) .. input:sub(i,i) .. input:sub(i+2), 1)
    if input:sub(i,i) == input:sub(i+1,i+1) then
      add(input:sub(1,i) .. input:sub(i+2), 1)
    end
  end
  for i = 1, #input do
    local prefix, suffix = input:sub(1,i), input:sub(i+1)
    if prefix:match("[zcs]$") and not suffix:match("^h") then add(prefix .. "h" .. suffix, 2) end
    if prefix:match("[aeio]n$") then add(prefix .. "g" .. suffix, 2) end
    -- xu+a is segmentable even when the intended single syllable was xuan.
    if prefix:match("[jqx]ua$") then add(prefix .. "n" .. suffix, 2) end
    if not full_ok and prefix:match("[zcs]h$") and suffix:match("^g") then
      add(prefix .. "an" .. suffix, 2)
    end
  end
  if not full_ok then
    for i = math.max(1, bad_pos-2), math.min(#input+1, bad_pos+2) do
      for letter in ("hgniuaeo"):gmatch(".") do
        add(input:sub(1,i-1) .. letter .. input:sub(i), 2)
      end
    end
    for i = math.max(1, bad_pos-2), math.min(#input, bad_pos+2) do
      add(input:sub(1,i-1) .. input:sub(i+1), 2)
    end
  end
  if #input >= 4 and #input <= 12 and (not full_ok or #result < 3) then
    for i = 1, #input do
      local ch = input:sub(i, i)
      local prev = i > 1 and neighbors[input:sub(i-1, i-1)] or nil
      local next_n = i < #input and neighbors[input:sub(i+1, i+1)] or nil
      if (prev and prev:find(ch, 1, true)) or (next_n and next_n:find(ch, 1, true)) then
        add(input:sub(1,i-1) .. input:sub(i+1), 2)
      end
    end
  end
  local function replace(first, last)
    for i = first, last do
      for letter in neighbors[input:sub(i,i)]:gmatch(".") do
        add(input:sub(1,i-1) .. letter .. input:sub(i+1), 3)
      end
    end
  end
  local try_all_keys = #input <= 10 and #result < 3
  if not full_ok then replace(math.max(1,bad_pos-1), math.min(#input,bad_pos+1)) end
  if try_all_keys then replace(1, #input) end
  table.sort(result, function(a, b)
    if a.tier ~= b.tier then return a.tier < b.tier end
    if a.count ~= b.count then return a.count < b.count end
    return a.order < b.order
  end)
  return result
end

local function translator(env, name)
  local ok, component = pcall(Component.Translator, env.engine, "", name)
  if ok and component then return component end
  ok, component = pcall(Component.Translator, env.engine, env.engine.schema, "", name)
  if ok then return component end
end

function M.init(env)
  local schema = env.engine.schema
  local config = schema and schema.config
  -- In Weasel 0.17 a bare ticket with an empty namespace reads "/dictionary".
  -- Bind the component to the same "translator" section as the schema's native engine.
  if config and config:get_string("translator/dictionary") then
    env.translator = translator(env, "script_translator@translator")
  end
  env.translator = env.translator or translator(env, "script_translator")
  if not config or config:get_string("melt_eng/dictionary") then
    env.eng_translator = translator(env, "table_translator@melt_eng")
  end
end

local function is_phrase(c)
  return c.type == "phrase" or c.type == "user_phrase"
end

-- Translators can expose thousands of prefix completions. Never drain the iterator.
local function probe(translator, input, seg, limit, accept)
  local translation = translator:query(input, seg)
  if translation then
    local scans = 0
    for cand in translation:iter() do
      if accept(cand) then return true end
      scans = scans + 1
      if scans >= limit then break end
    end
  end
  return false
end

local function correct(input, seg, env, output)
  if env.eng_translator then
    local ok, exact = pcall(probe, env.eng_translator, input, seg, 8, function(c)
      return c._end == seg._end and c.text:lower() == input
    end)
    if ok and exact then return end
  end
  local full_ok, _, bad_pos = segment_full(input)
  if full_ok and probe(env.translator, input, seg, 2, function(c)
    return c._end == seg._end and (is_phrase(c) or (#input >= 7 and c.type == "sentence"))
  end) then return end
  -- Skip expensive correction while the user is mid-syllable at the tail of valid input.
  if not full_ok and bad_pos <= #input and prefixes[input:sub(bad_pos)] then
    return
  end

  local seen, seconds, sentences = {}, {}, {}
  local function emit(cand, fixed)
    if seen[cand.text] then return end
    seen[cand.text] = true
    local c = Candidate("corrector", seg.start, seg._end, cand.text, "〔" .. fixed .. "〕")
    local penalty = full_ok and 0.5 or 0
    pcall(function() c.quality = (cand.quality or 0) - penalty end)
    output[#output+1] = c
  end
  local fixes = repairs(input, full_ok, bad_pos)
  for i = 1, math.min(4, #fixes) do
    local fixed = fixes[i].fixed
    local phrases, sentence = {}, nil
    probe(env.translator, fixed, seg, 8, function(c)
      -- Native offsets refer to the queried spelling, which may be longer than input.
      if c._end == seg.start + #fixed and not seen[c.text] then
        if is_phrase(c) and (not phrases[1] or phrases[1].text ~= c.text) then
          phrases[#phrases+1] = c
        elseif not full_ok and c.type == "sentence" and not sentence then
          sentence = c
        end
      end
      return #phrases == 2
    end)
    if phrases[1] then
      emit(phrases[1], fixed)
      if #output == 4 then return end
      if phrases[2] then seconds[#seconds+1] = {phrases[2], fixed} end
    elseif sentence then
      sentences[#sentences+1] = {sentence, fixed}
    end
  end
  -- Give distinct spellings a slot before filling with homophones or synthetic sentences.
  for _, batch in ipairs({seconds, sentences}) do
    for _, item in ipairs(batch) do
      emit(item[1], item[2])
      if #output == 4 then return end
    end
  end
end

local MAX_CACHE_ENTRIES = 32

function M.func(input, seg, env)
  if env.busy then return end
  if not env.translator or #input < 3 or #input > 20 or not input:match("^[a-z]+$") then return end
  local cache_key = tostring(seg.start) .. ":" .. tostring(seg._end) .. ":" .. input
  local cache = env.memo
  if cache and cache[cache_key] then
    for _, c in ipairs(cache[cache_key]) do yield(c) end
    return
  end
  env.busy = true
  local output = {}
  local ok = pcall(correct, input, seg, env, output)
  -- A translation coroutine may be discarded after its first yield.
  env.busy = false
  if ok then
    if not cache then
      cache = {}
      env.memo = cache
      env.memo_count = 0
    end
    if (env.memo_count or 0) >= MAX_CACHE_ENTRIES then
      cache = {}
      env.memo = cache
      env.memo_count = 0
    end
    cache[cache_key] = output
    env.memo_count = (env.memo_count or 0) + 1
    for _, c in ipairs(output) do yield(c) end
  end
end

function M.fini(env)
  env.translator, env.eng_translator, env.busy, env.memo, env.memo_count = nil, nil, false, nil, 0
end

return M
