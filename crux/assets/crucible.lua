-- Native Rex UI actions for Crucible and crux.

local function parse_pwd(raw)
  if type(raw) ~= "string" or raw == "" then return nil end
  local path = raw
  if path:sub(1, 7) == "file://" then
    path = path:gsub("^file://[^/]*", "")
  end
  path = path:gsub("%%(%x%x)", function(hex)
    return string.char(tonumber(hex, 16))
  end)
  if path == "" then return nil end
  return path
end

local function focused_cwd(ctx)
  local info, err = rex.block.call("com.superlogical.terminal", "pwd", {
    block_id = ctx.block_id,
  })
  if info == nil then
    return nil, "could not read focused terminal directory: " .. tostring(err)
  end
  local dir = parse_pwd(info.pwd)
  if dir == nil then
    return nil, "focused terminal has not reported a working directory"
  end
  return dir, nil
end

local function file_exists(path)
  local f = io.open(path, "r")
  if f ~= nil then
    f:close()
    return true
  end
  return false
end

local function find_bin(name, dir)
  if type(dir) == "string" and dir ~= "" then
    local local_candidates = {
      dir .. "/target/release/" .. name,
      dir .. "/target/debug/" .. name,
    }
    for _, path in ipairs(local_candidates) do
      if file_exists(path) then return path end
    end
  end

  local r = rex.exec({ name, "--help" }, { timeout = 3 })
  if r ~= nil and r.ok then return name end

  local home = os.getenv("HOME") or ""
  local candidates = {
    home .. "/.cargo/bin/" .. name,
    home .. "/.local/bin/" .. name,
    "/opt/homebrew/bin/" .. name,
    "/usr/local/bin/" .. name,
  }
  for _, path in ipairs(candidates) do
    if file_exists(path) then return path end
  end
  return nil
end

local function exec_json(argv, opts)
  local r, err = rex.exec(argv, opts)
  if r == nil then
    error("failed to run " .. argv[1] .. ": " .. tostring(err), 0)
  end
  if not r.ok then
    local msg = (r.stderr or ""):gsub("%s+$", "")
    error(msg ~= "" and msg or (argv[1] .. " exited with status " .. tostring(r.code)), 0)
  end
  local parsed, json_err = rex.json.decode(r.stdout)
  if parsed == nil then
    error("failed to parse JSON from " .. argv[1] .. ": " .. tostring(json_err), 0)
  end
  return parsed
end

local function format_program_status(block_id)
  local res = rex.block.call("com.superlogical.terminal", "program_status", {
    block_id = block_id,
  })
  if type(res) ~= "table" then return nil, nil end

  local records = res.records or res.statuses or res
  if type(records) ~= "table" then return nil, nil end

  local latest = records[#records] or records
  if type(latest) ~= "table" or type(latest.state) ~= "string" then
    return nil, nil
  end

  local detail = latest.state
  if type(latest.progress) == "number" then
    detail = detail .. " " .. tostring(math.floor(latest.progress)) .. "%"
  end
  local subtitle = type(latest.message) == "string" and latest.message ~= "" and latest.message or nil
  return detail, subtitle
end

-- 1. Jump to any labeled task/block in the current session with live status.
rex.action{
  name        = "crucible_focus_task",
  title       = "Crucible: Focus Task…",
  description = "Pick a Crucible task pane (including overflow tabs) and focus it.",
  category    = "Crucible",
  keywords    = "crucible task pane graph jump focus",
  args        = { zoom = "boolean?" },
  run         = function(ctx, args)
    local view, err = rex.session.view{}
    if view == nil then
      error("could not inspect session: " .. tostring(err), 0)
    end

    local labeled = {}
    local all = {}
    for _, win in ipairs(view.windows or {}) do
      for _, layer in ipairs(win.layers or {}) do
        for _, block in ipairs(layer.blocks or {}) do
          local label = block.label or block.block_id
          local detail, status_msg = format_program_status(block.block_id)
          local sub = win.label or win.window_id
          if status_msg then
            sub = sub .. " — " .. status_msg
          end
          local icon = "terminal"
          if label == "task-graph" then
            icon = "branch"
          elseif label == "run-logs" then
            icon = "document"
          end
          local item = {
            id       = block.block_id,
            title    = label,
            subtitle = sub,
            detail   = detail or (layer.kind == "floating" and "floating" or nil),
            icon     = icon,
          }
          all[#all + 1] = item
          if label ~= "shell" then
            labeled[#labeled + 1] = item
          end
        end
      end
    end

    local items = (#labeled > 0) and labeled or all
    if #items == 0 then
      error("no terminal panes found in this session", 0)
    end

    local chosen, why = rex.ui.pick{
      title       = "Crucible: Focus Task",
      placeholder = "Filter panes by task name or tab",
      items       = items,
    }
    if chosen == nil then
      if why == "cancelled" then return end
      error("picker failed: " .. tostring(why), 0)
    end

    local _, focus_err = rex.session.focus_block{ block_id = chosen }
    if focus_err ~= nil then
      error("failed to focus block: " .. tostring(focus_err), 0)
    end
    if args.zoom then
      rex.session.zoom_block{ block_id = chosen, zoom = true }
    end
    return { block_id = chosen }
  end,
}

-- 2. Toggle a floating run-logs layer (or float an existing run-logs pane).
rex.action{
  name        = "crucible_toggle_logs",
  title       = "Crucible: Peek Run Logs",
  description = "Toggle a floating overlay showing Crucible's interactive run-logs.",
  category    = "Crucible",
  keywords    = "crucible logs float overlay tail",
  run         = function(ctx)
    local view, err = rex.session.view{}
    if view == nil then
      error("could not inspect session: " .. tostring(err), 0)
    end

    local tiled_logs_block = nil
    for _, win in ipairs(view.windows or {}) do
      for _, layer in ipairs(win.layers or {}) do
        for _, block in ipairs(layer.blocks or {}) do
          if block.label == "run-logs" then
            if layer.kind == "floating" then
              rex.session.close_layer{ layer_id = layer.layer_id }
              return { action = "closed", layer_id = layer.layer_id }
            end
            tiled_logs_block = block.block_id
          end
        end
      end
    end

    if tiled_logs_block ~= nil then
      local _, focus_err = rex.session.focus_block{ block_id = tiled_logs_block }
      if focus_err ~= nil then
        error("failed to focus run-logs: " .. tostring(focus_err), 0)
      end
      return { action = "focused", block_id = tiled_logs_block }
    end

    local dir = focused_cwd(ctx)
    local log_path = nil
    if dir ~= nil then
      local r = rex.exec(
        { "find", dir, "-maxdepth", "4", "-name", "interactive.log", "-type", "f" },
        { timeout = 5 }
      )
      if r ~= nil and r.ok then
        log_path = r.stdout:match("([^\n]+)")
      end
    end
    if log_path == nil or log_path == "" then
      error("no run-logs pane or interactive.log found", 0)
    end

    local layer, layer_err = rex.session.new_layer{
      bounds = { 0.08, 0.1, 0.84, 0.78 },
      focus  = true,
      layout = rex.layout.block{
        flavor  = "com.superlogical.terminal.shell",
        options = {
          cwd     = dir,
          command = { "tail", "-n", "50", "-f", log_path },
          exit    = { on_completion = false },
        },
      },
    }
    if layer == nil then
      error("failed to open floating logs: " .. tostring(layer_err), 0)
    end
    local block_id = layer.block_ids and layer.block_ids[1]
    if block_id ~= nil then
      rex.session.set_block_label{ block_id = block_id, label = "run-logs" }
    end
    return { action = "opened", layer_id = layer.layer_id, log_path = log_path }
  end,
}

-- 3. Review and approve pending controller scope approvals natively (Mac + iOS).
rex.action{
  name        = "crucible_approvals",
  title       = "Crucible: Pending Approvals…",
  description = "List pending crux scope approvals and inspect or approve one.",
  category    = "Crucible",
  keywords    = "crucible crux approve scope gate review",
  run         = function()
    local crux = find_bin("crux")
    if crux == nil then
      error("crux binary not found in PATH or ~/.cargo/bin", 0)
    end

    local data = exec_json({ crux, "approvals", "--json" }, { timeout = 15 })
    local awaiting = data.awaiting_approval or {}
    if #awaiting == 0 then
      rex.ui.pick{
        title = "Crucible: No Pending Approvals",
        items = { { id = "ok", title = "All clear — no scopes awaiting approval", icon = "star" } },
      }
      return { pending = 0 }
    end

    local items = {}
    local by_key = {}
    for _, a in ipairs(awaiting) do
      by_key[a.key] = a
      items[#items + 1] = {
        id       = a.key,
        title    = a.key,
        subtitle = (type(a.approval_pr) == "string" and a.approval_pr ~= "") and a.approval_pr or ("scope #" .. tostring(a.scope_id)),
        detail   = a.stale and "stale" or ("scope " .. tostring(a.scope_id)),
        icon     = "star",
      }
    end

    local key, why = rex.ui.pick{
      title       = "Crucible: Pending Approvals",
      placeholder = "Choose an issue to review or approve",
      items       = items,
    }
    if key == nil then
      if why == "cancelled" then return end
      error("picker failed: " .. tostring(why), 0)
    end

    local action, action_why = rex.ui.pick{
      title = "Approval: " .. key,
      items = {
        { id = "detail",  title = "Inspect Approval Detail", subtitle = "Open crux approval-detail in a floating pane", icon = "document" },
        { id = "approve", title = "Approve Scope Pack",      subtitle = "Run crux approve " .. key,                     icon = "star" },
      },
    }
    if action == nil then
      if action_why == "cancelled" then return end
      error("picker failed: " .. tostring(action_why), 0)
    end

    if action == "detail" then
      local layer, layer_err = rex.session.new_layer{
        bounds = { 0.1, 0.1, 0.8, 0.78 },
        focus  = true,
        layout = rex.layout.block{
          flavor  = "com.superlogical.terminal.shell",
          options = {
            command = { crux, "approval-detail", key },
            exit    = { on_completion = false },
          },
        },
      }
      if layer == nil then
        error("failed to open approval detail: " .. tostring(layer_err), 0)
      end
      return { key = key, action = "detail", layer_id = layer.layer_id }
    end

    local ack = exec_json({ crux, "approve", key, "--json" }, { timeout = 15 })
    return { key = key, action = "approved", result = ack }
  end,
}

-- 4. Pick an active/recent controller playbook run and stream its session in a split.
rex.action{
  name        = "crucible_watch_run",
  title       = "Crucible: Watch Controller Run…",
  description = "Pick a crux playbook run and stream its engine session in a new split.",
  category    = "Crucible",
  keywords    = "crucible crux run stream watch session logs",
  run         = function(ctx)
    local crux = find_bin("crux")
    if crux == nil then
      error("crux binary not found in PATH or ~/.cargo/bin", 0)
    end

    local runs = exec_json({ crux, "playbook-runs", "--json" }, { timeout = 15 })
    if type(runs) ~= "table" or #runs == 0 then
      error("no controller playbook runs found", 0)
    end

    local items = {}
    for _, run in ipairs(runs) do
      local cost = ""
      if type(run.cost_usd) == "number" and type(run.max_cost) == "number" then
        cost = string.format(" $%.2f/$%.2f", run.cost_usd, run.max_cost)
      end
      local sub = run.parked_reason or run.secrets_refusal
      if (sub == nil or sub == "") and type(run.created_by) == "string" then
        sub = "by " .. run.created_by
      end
      items[#items + 1] = {
        id       = run.key,
        title    = run.key .. " — " .. (run.playbook or ""),
        subtitle = sub,
        detail   = (run.status or "") .. cost,
        icon     = "server",
      }
    end

    local key, why = rex.ui.pick{
      title       = "Crucible: Watch Controller Run",
      placeholder = "Filter by key, playbook, or status",
      items       = items,
    }
    if key == nil then
      if why == "cancelled" then return end
      error("picker failed: " .. tostring(why), 0)
    end

    local split, split_err = rex.session.new_split{
      anchor_id = ctx.block_id,
      direction = "horizontal",
      side      = "after",
      focus     = true,
      layout    = rex.layout.block{
        flavor  = "com.superlogical.terminal.shell",
        options = {
          command = { crux, "run-session", key, "-f" },
          exit    = { on_completion = false },
        },
      },
    }
    if split == nil then
      error("failed to open split: " .. tostring(split_err), 0)
    end

    local block_id = split.block_ids and split.block_ids[1]
    if block_id ~= nil then
      rex.session.set_block_label{ block_id = block_id, label = "crux " .. key }
    end
    return { key = key, block_id = block_id }
  end,
}

-- 5. Pick a local crucible.toml manifest and launch `crucible plan run --interactive --mux rex`.
rex.action{
  name        = "crucible_run_playbook",
  title       = "Crucible: Run Local Playbook…",
  description = "Discover local crucible.toml manifests and launch an interactive Rex playbook run.",
  category    = "Crucible",
  keywords    = "crucible playbook manifest plan run interactive",
  run         = function(ctx)
    local dir, dir_err = focused_cwd(ctx)
    if dir == nil then error(dir_err, 0) end

    local crucible = find_bin("crucible", dir)
    if crucible == nil then
      error("crucible binary not found in target/, PATH, or ~/.cargo/bin", 0)
    end

    local help = rex.exec({ crucible, "plan", "run", "--help" }, { timeout = 5 })
    local supports_interactive = help ~= nil and help.ok and help.stdout:find("%-%-interactive") ~= nil

    local found, find_err = rex.exec(
      { "find", dir, "-maxdepth", "3", "-name", "crucible.toml", "-type", "f" },
      { timeout = 5 }
    )
    if found == nil then
      error("failed to search for crucible.toml: " .. tostring(find_err), 0)
    end

    local manifests = {}
    for line in found.stdout:gmatch("[^\n]+") do
      manifests[#manifests + 1] = line
    end
    table.sort(manifests)
    if #manifests == 0 then
      error("no crucible.toml found within 3 levels of " .. dir, 0)
    end

    local items = {}
    local kind_by_path = {}
    local prefix = dir .. "/"
    for _, path in ipairs(manifests) do
      local f = io.open(path, "r")
      local body = f and f:read("*a") or ""
      if f then f:close() end
      local is_playbook = body:find('type%s*=%s*"playbook"') ~= nil
      local kind = is_playbook and "playbook" or "loop"
      kind_by_path[path] = kind

      local rel = path:sub(1, #prefix) == prefix and path:sub(#prefix + 1) or path
      items[#items + 1] = {
        id       = path,
        title    = rel:gsub("/crucible%.toml$", ""),
        subtitle = rel,
        detail   = kind,
        icon     = is_playbook and "branch" or "code",
      }
    end

    local manifest, why = rex.ui.pick{
      title       = "Crucible: Run Local Playbook",
      placeholder = "Choose a crucible.toml manifest",
      items       = items,
    }
    if manifest == nil then
      if why == "cancelled" then return end
      error("picker failed: " .. tostring(why), 0)
    end

    local max_cost, cost_why = rex.ui.input{
      title       = "Cost ceiling (USD)",
      placeholder = "e.g. 1.00",
      value       = "1.00",
      confirm     = "Next",
    }
    if max_cost == nil then
      if cost_why == "cancelled" then return end
      error("cost prompt failed: " .. tostring(cost_why), 0)
    end

    local max_time, time_why = rex.ui.input{
      title       = "Wall-clock ceiling",
      placeholder = "e.g. 30m, 1h",
      value       = "30m",
      confirm     = "Launch in Rex",
    }
    if max_time == nil then
      if time_why == "cancelled" then return end
      error("time prompt failed: " .. tostring(time_why), 0)
    end

    local rel_pack = manifest:sub(1, #prefix) == prefix and manifest:sub(#prefix + 1) or manifest
    rel_pack = rel_pack:gsub("/?crucible%.toml$", ""):gsub("^examples/", "")
    if rel_pack == "" then
      rel_pack = dir:gsub("^.*/", "")
    end
    local tab_label = "crucible: " .. rel_pack

    local kind = kind_by_path[manifest] or "playbook"
    local argv
    if kind == "playbook" then
      argv = {
        crucible, "plan", "run",
        "--manifest", manifest,
        "--max-cost", max_cost,
        "--max-time", max_time,
      }
      if supports_interactive then
        argv[#argv + 1] = "--interactive"
        argv[#argv + 1] = "--mux"
        argv[#argv + 1] = "rex"
        argv[#argv + 1] = "--mux-session"
        argv[#argv + 1] = tab_label
      end
    else
      argv = {
        crucible,
        "--manifest", manifest,
        "--max-cost", max_cost,
        "--max-time", max_time,
      }
    end

    local win, win_err = rex.session.new_window{
      window_label = tab_label,
      focus        = true,
      layout       = rex.layout.block{
        flavor  = "com.superlogical.terminal.shell",
        options = {
          cwd     = dir,
          command = argv,
          exit    = { on_completion = false },
        },
      },
    }
    if win == nil then
      error("failed to launch playbook tab: " .. tostring(win_err), 0)
    end

    local block_id = win.block_ids and win.block_ids[1]
    if block_id ~= nil then
      rex.session.set_block_label{ block_id = block_id, label = tab_label }
    end
    return { manifest = manifest, kind = kind, window_id = win.window_id, block_id = block_id }
  end,
}

-- Helpers for dynamic OpenShell sandbox Rex hosts (~/.local/state/crucible/hosts.{json,lua}).
local function state_dir()
  local home = os.getenv("HOME") or ""
  return home .. "/.local/state/crucible"
end

local function load_attached_hosts()
  local f = io.open(state_dir() .. "/hosts.json", "r")
  if f == nil then return {} end
  local raw = f:read("*a")
  f:close()
  local parsed = rex.json.decode(raw)
  return type(parsed) == "table" and parsed or {}
end

local function save_attached_hosts(hosts)
  local dir = state_dir()
  rex.exec({ "mkdir", "-p", dir }, { timeout = 3 })

  local jf = assert(io.open(dir .. "/hosts.json", "w"))
  jf:write(rex.json.encode(hosts, { indent = true }))
  jf:close()

  local lines = { "-- Managed by crucible.lua (do not edit by hand)." }
  local names = {}
  for name in pairs(hosts) do
    names[#names + 1] = name
  end
  table.sort(names)
  for _, name in ipairs(names) do
    local entry = hosts[name]
    if type(entry) == "table" and type(entry.endpoint) == "string" then
      lines[#lines + 1] = string.format(
        'rex.host{ label = %q, endpoint = %q, icon = "server" }',
        entry.label or name,
        entry.endpoint
      )
    end
  end
  lines[#lines + 1] = ""

  local lf = assert(io.open(dir .. "/hosts.lua", "w"))
  lf:write(table.concat(lines, "\n"))
  lf:close()
end

local function port_for_sandbox(name)
  local h = 0
  for i = 1, #name do
    h = (h * 31 + name:byte(i)) % 700
  end
  return 17300 + h
end

local function reload_rex_config()
  local rex_bin = find_bin("rex") or "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"
  rex.exec.start(
    { "sh", "-c", 'sleep 0.1 && "$1" config reload', "sh", rex_bin },
    { detach = true, stdout = false, stderr = false }
  )
end

-- 6. Attach an OpenShell sandbox's embedded Rex server via gRPC gateway forward.
rex.action{
  name        = "crucible_attach_sandbox",
  title       = "Crucible: Attach Sandbox…",
  description = "Forward an OpenShell sandbox's Rex server over gRPC and register it as a Rex host.",
  category    = "Crucible",
  keywords    = "crucible openshell sandbox attach remote host grpc",
  args        = {
    sandbox     = "string?",
    target_port = "integer?",
  },
  run = function(_, args)
    local openshell = find_bin("openshell")
    if openshell == nil then
      error("openshell binary not found in PATH or ~/.local/bin", 0)
    end

    local data = exec_json({ openshell, "sandbox", "list", "-o", "json" }, { timeout = 10 })
    local sandboxes = data.sandboxes or {}
    if #sandboxes == 0 then
      error("no OpenShell sandboxes found on the active gateway", 0)
    end

    local chosen = args.sandbox
    if chosen == nil then
      local items = {}
      for _, sb in ipairs(sandboxes) do
        items[#items + 1] = {
          id       = sb.name,
          title    = sb.name,
          subtitle = "workspace: " .. (sb.workspace or "default") .. (sb.created_at and (" · " .. sb.created_at) or ""),
          detail   = sb.phase or "",
          icon     = "server",
        }
      end
      local why
      chosen, why = rex.ui.pick{
        title       = "Crucible: Attach OpenShell Sandbox",
        placeholder = "Filter sandboxes by name",
        items       = items,
      }
      if chosen == nil then
        if why == "cancelled" then return end
        error("picker failed: " .. tostring(why), 0)
      end
    end

    local hosts = load_attached_hosts()
    local existing = hosts[chosen]
    if type(existing) == "table" and type(existing.pid) == "number" then
      rex.exec({ "kill", tostring(existing.pid) }, { timeout = 3 })
    end

    local target_port = args.target_port or 7297
    local local_port = port_for_sandbox(chosen)
    local handle, start_err = rex.exec.start({
      openshell, "forward", "service", chosen,
      "--target-port", tostring(target_port),
      "--local", "127.0.0.1:" .. tostring(local_port),
    }, {
      detach = true,
      stdout = false,
      stderr = false,
    })
    if handle == nil then
      error("failed to start openshell gRPC forward: " .. tostring(start_err), 0)
    end

    local endpoint = "http://127.0.0.1:" .. tostring(local_port)
    hosts[chosen] = {
      label    = chosen,
      endpoint = endpoint,
      pid      = handle.pid,
    }
    save_attached_hosts(hosts)
    reload_rex_config()

    return {
      sandbox  = chosen,
      endpoint = endpoint,
      pid      = handle.pid,
    }
  end,
}

-- 7. Attach a Kubernetes/OpenShift Crucible runner pod's Rex server via port-forward.
rex.action{
  name        = "crucible_attach_pod",
  title       = "Crucible: Attach Runner Pod…",
  description = "Port-forward a Crucible runner pod's loopback Rex server and register it as a Rex host.",
  category    = "Crucible",
  keywords    = "crucible kubernetes openshift pod attach runner remote host",
  args        = {
    pod         = "string?",
    namespace   = "string?",
    target_port = "integer?",
  },
  run = function(_, args)
    local kube = find_bin("kubectl") or find_bin("oc")
    if kube == nil then
      error("neither kubectl nor oc found in PATH", 0)
    end

    local list_argv = { kube, "get", "pods", "-l", "app.kubernetes.io/managed-by=crucible", "-o", "json" }
    if args.namespace ~= nil and args.namespace ~= "" then
      list_argv[#list_argv + 1] = "-n"
      list_argv[#list_argv + 1] = args.namespace
    else
      list_argv[#list_argv + 1] = "-A"
    end

    local data = exec_json(list_argv, { timeout = 15 })
    local pods = data.items or {}
    if #pods == 0 then
      error("no Crucible runner pods found (selector app.kubernetes.io/managed-by=crucible)", 0)
    end

    local by_id = {}
    local items = {}
    for _, pod in ipairs(pods) do
      local meta = pod.metadata or {}
      local status = pod.status or {}
      local ns = meta.namespace or "default"
      local name = meta.name or ""
      local id = ns .. "/" .. name
      by_id[id] = { namespace = ns, name = name, phase = status.phase or "" }
      items[#items + 1] = {
        id       = id,
        title    = name,
        subtitle = ns,
        detail   = status.phase or "",
        icon     = "server",
      }
    end

    local chosen_id
    if args.pod ~= nil then
      chosen_id = (args.namespace or "default") .. "/" .. args.pod
      if by_id[chosen_id] == nil then
        by_id[chosen_id] = { namespace = args.namespace or "default", name = args.pod }
      end
    else
      local why
      chosen_id, why = rex.ui.pick{
        title       = "Crucible: Attach Runner Pod",
        placeholder = "Filter runner pods by name or namespace",
        items       = items,
      }
      if chosen_id == nil then
        if why == "cancelled" then return end
        error("picker failed: " .. tostring(why), 0)
      end
    end

    local pod_info = by_id[chosen_id]
    local hosts = load_attached_hosts()
    local existing = hosts[chosen_id]
    if type(existing) == "table" and type(existing.pid) == "number" then
      rex.exec({ "kill", tostring(existing.pid) }, { timeout = 3 })
    end

    local target_port = args.target_port or 7297
    local local_port = port_for_sandbox(chosen_id)
    local handle, start_err = rex.exec.start({
      kube, "port-forward",
      "-n", pod_info.namespace,
      "--address", "127.0.0.1",
      "pod/" .. pod_info.name,
      tostring(local_port) .. ":" .. tostring(target_port),
    }, {
      detach = true,
      stdout = false,
      stderr = false,
    })
    if handle == nil then
      error("failed to start port-forward: " .. tostring(start_err), 0)
    end

    local endpoint = "http://127.0.0.1:" .. tostring(local_port)
    hosts[chosen_id] = {
      label    = pod_info.name,
      endpoint = endpoint,
      pid      = handle.pid,
    }
    save_attached_hosts(hosts)
    reload_rex_config()

    return {
      pod       = pod_info.name,
      namespace = pod_info.namespace,
      endpoint  = endpoint,
      pid       = handle.pid,
    }
  end,
}

-- 8. Attach a running controller run's Rex server via `crux rex-attach` (no kubectl needed).
rex.action{
  name        = "crucible_attach_run",
  title       = "Crucible: Attach Controller Run…",
  description = "Tunnel a running controller run's Rex server through crux and register it as a Rex host.",
  category    = "Crucible",
  keywords    = "crucible crux run attach remote host live",
  args        = { run_id = "string?" },
  run         = function(ctx, args)
    local dir = focused_cwd(ctx)
    local crux = find_bin("crux", dir)
    if crux == nil then
      error("crux binary not found in target/, PATH, or ~/.cargo/bin", 0)
    end

    local chosen = args.run_id
    local chosen_label = chosen
    if chosen == nil then
      local data = exec_json({ crux, "runs", "--status", "running", "--json" }, { timeout = 15 })
      local runs = data.runs or data
      if type(runs) ~= "table" or #runs == 0 then
        error("no running controller runs found", 0)
      end

      local items = {}
      local labels = {}
      for _, r in ipairs(runs) do
        local id = r.id or r.run_id
        if type(id) == "string" and id ~= "" then
          local label = r.display_name or r.issue_key or id
          labels[id] = label
          items[#items + 1] = {
            id       = id,
            title    = label,
            subtitle = (r.repo or "") .. (r.pod and (" · " .. r.pod) or ""),
            detail   = r.status or "running",
            icon     = "server",
          }
        end
      end
      if #items == 0 then
        error("no running controller runs found", 0)
      end

      local why
      chosen, why = rex.ui.pick{
        title       = "Crucible: Attach Controller Run",
        placeholder = "Filter running runs by name, issue, or pod",
        items       = items,
      }
      if chosen == nil then
        if why == "cancelled" then return end
        error("picker failed: " .. tostring(why), 0)
      end
      chosen_label = labels[chosen] or chosen
    end

    local hosts = load_attached_hosts()
    local key = "run:" .. chosen
    local existing = hosts[key]
    if type(existing) == "table" and type(existing.pid) == "number" then
      rex.exec({ "kill", tostring(existing.pid) }, { timeout = 3 })
    end

    local local_port = port_for_sandbox(key)
    local handle, start_err = rex.exec.start({
      crux, "rex-attach", chosen,
      "--local", "127.0.0.1:" .. tostring(local_port),
    }, {
      detach = true,
      stdout = false,
      stderr = false,
    })
    if handle == nil then
      error("failed to start crux rex-attach: " .. tostring(start_err), 0)
    end

    local endpoint = "http://127.0.0.1:" .. tostring(local_port)
    hosts[key] = {
      label    = chosen_label,
      endpoint = endpoint,
      pid      = handle.pid,
    }
    save_attached_hosts(hosts)
    reload_rex_config()

    return {
      run_id   = chosen,
      endpoint = endpoint,
      pid      = handle.pid,
    }
  end,
}

-- 9. Detach a previously attached sandbox, controller run, or runner pod and stop its forwarder.
rex.action{
  name        = "crucible_detach_sandbox",
  title       = "Crucible: Detach Host…",
  description = "Stop an attached sandbox or runner pod forwarder and remove it from Rex hosts.",
  category    = "Crucible",
  keywords    = "crucible openshell sandbox pod detach disconnect host",
  args        = { sandbox = "string?" },
  run         = function(_, args)
    local hosts = load_attached_hosts()
    local items = {}
    for name, entry in pairs(hosts) do
      items[#items + 1] = {
        id       = name,
        title    = name,
        subtitle = entry.endpoint or "",
        detail   = entry.pid and ("pid " .. tostring(entry.pid)) or nil,
        icon     = "server",
      }
    end
    table.sort(items, function(a, b) return a.id < b.id end)
    if #items == 0 then
      error("no attached OpenShell sandboxes found", 0)
    end

    local chosen = args.sandbox
    if chosen == nil then
      local why
      chosen, why = rex.ui.pick{
        title       = "Crucible: Detach OpenShell Sandbox",
        placeholder = "Choose a sandbox to disconnect",
        items       = items,
      }
      if chosen == nil then
        if why == "cancelled" then return end
        error("picker failed: " .. tostring(why), 0)
      end
    end

    local entry = hosts[chosen]
    if entry == nil then
      error("sandbox not attached: " .. tostring(chosen), 0)
    end
    if type(entry.pid) == "number" then
      rex.exec({ "kill", tostring(entry.pid) }, { timeout = 3 })
    end
    hosts[chosen] = nil
    save_attached_hosts(hosts)
    reload_rex_config()

    return { detached = chosen }
  end,
}
