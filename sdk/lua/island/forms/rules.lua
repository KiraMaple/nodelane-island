local p = island.prefs
local rules = {}
local function option(value, label) return { value = value, label = label } end
local operators = {
  option("contains", "包含"), option("excludes", "不包含"),
  option("equals", "等于"), option("prefix", "开头是"),
}

local function matches(term, record)
  local value = record[term.field]
  if value == nil then return false end
  local text, wanted = tostring(value):lower(), term.value:lower()
  if term.op == "equals" then return text == wanted end
  if term.op == "prefix" then return text:sub(1, #wanted) == wanted end
  -- 关键词按字面量查找，避免把用户输入误当成 Lua 模式。
  local found = text:find(wanted, 1, true) ~= nil
  if term.op == "contains" then return found end
  if term.op == "excludes" then return not found end
  error("unknown condition operator")
end

local function hit(rule, record)
  if #rule.conditions == 0 then return false end
  local all = rule.match == "all"
  for _, term in ipairs(rule.conditions) do
    if matches(term, record) ~= all then return not all end
  end
  return all
end

-- 第一条命中即为最终决定，未命中交给插件选择默认策略。
function rules.evaluate(items, record)
  for _, rule in ipairs(items) do
    if rule.enabled ~= false and hit(rule, record) then return rule.decision, rule.id end
  end
end

function rules.spec(f, spec)
  local fields = spec.fields
  assert(fields[1], "rules require at least one field")
  local editor = f.form {
    title = "编辑规则",
    fields = {
      f.text("name", "名称", { required = true }),
      f.select("match", "匹配条件", { options = { option("all","全部满足"), option("any","任一满足") } }),
      { kind = "conditions", key = "conditions", label = "条件", options = fields, default = {},
        validate = function(terms)
          if #terms == 0 then return "请至少添加一个条件" end
          for _, term in ipairs(terms) do
            if not term.value:find("%S") then return "请填写条件的匹配值" end
          end
        end },
      f.select("decision", "命中后", { options = { option("include","包含"), option("exclude","排除") } }),
    },
  }
  if spec.sample then
    editor.test = function(rule) return hit(rule, spec.sample()) end
    editor.test_labels = { "测试规则", "样本命中", "样本未命中" }
  end
  return f.entities {
    key = spec.key, title = spec.title, add_label = "添加规则", searchable = true,
    toggleable = true, batch = true, reorderable = true, editor = editor,
    item = function(rule)
      return { title = rule.name, subtitle = ("%s · %d 项条件 · %s"):format(
        rule.match == "all" and "全部满足" or "任一满足", #rule.conditions,
        rule.decision == "include" and "包含" or "排除") }
    end,
  }
end

function rules.controls(d, spec, bind, change)
  local terms = d.values[spec.key]
  local nodes = {}
  for i, term in ipairs(terms) do
    local function update(key)
      return bind(term.id .. ":" .. key, function(value)
        local next_terms = d.copy(terms)
        next_terms[i][key] = value
        change(spec, next_terms)
      end)
    end
    nodes[i] = p.card { id = term.id, title = "条件 " .. i, children = {
      p.select { label = "字段", options = spec.options, value = term.field, on_change = update("field") },
      p.select { label = "比较", options = operators, value = term.op, on_change = update("op") },
      p.text { label = "匹配值", value = term.value, on_change = update("value") },
      p.action { label = "移除条件", style = "subtle", on_click = bind(term.id .. ":remove", function()
        local next_terms = d.copy(terms)
        table.remove(next_terms, i)
        change(spec, next_terms)
      end) },
    } }
  end
  nodes[#nodes + 1] = p.action { label = "添加条件", on_click = bind("add", function()
    local next_terms = d.copy(terms)
    next_terms[#terms + 1] = { id = d.ctx.new_id(), field = spec.options[1].value, op = "contains", value = "" }
    change(spec, next_terms)
  end) }
  return p.stack { id = spec.key, children = nodes }
end

return rules
