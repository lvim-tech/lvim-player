--- lvim-player in Neovim: a sound or a video played over a window (the preview of lvim-commander, of lvim-picker), in the
--- quality of the terminal. `lvim-player --serve` plays it and sends the pictures to the terminal's device itself, as
--- lvim-image does; here a float over the window lays the cells they show in (kitty's Unicode placeholders) and the bar:
--- ▶ / ‖ / ■, the played line (a picture too), the time, the volume, the keys. The keys are the player's while it is
--- open (the float has the focus): the same as in lvc and lfz. `f` is the whole screen (mpv's engine, our bar).
---
---   require("lvim-player").open({ win = <the window>, path = <file>, paused = false })
local M = {}

local api = vim.api

M.config = {
    --- the program (`lvim-player`, on PATH)
    program = "lvim-player",
    volume = 0.8,
}

---@param opts table?
function M.setup(opts)
    M.config = vim.tbl_deep_extend("force", M.config, opts or {})
end

local AUDIO = { "mp3", "flac", "wav", "ogg", "oga", "opus", "m4a", "aac", "wma", "aiff", "aif", "alac", "ape", "mka", "wv" }
local VIDEO = { "mp4", "mkv", "webm", "mov", "avi", "m4v", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "3gp", "ogv" }
local KIND = {}
for _, e in ipairs(AUDIO) do
    KIND[e] = "audio"
end
for _, e in ipairs(VIDEO) do
    KIND[e] = "video"
end

--- "audio" or "video" for a file the player plays (by its extension), else nil.
---@param path string?
---@return "audio"|"video"|nil
function M.kind(path)
    local ext = path and path:match("%.([%w]+)$")
    return ext and KIND[ext:lower()] or nil
end

--- Is the program there?
---@return boolean
function M.available()
    return vim.fn.executable(M.config.program) == 1
end

-- ── the terminal ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────

local tty_path
--- A line in the player's log (`:echo stdpath("log")` .. "/lvim-player.log"): what was opened, what the program said on stderr, how it
--- ended and why the player closed; the first place to look when it does not show.
---@param fmt string
local function log(fmt, ...)
    local ok, line = pcall(string.format, fmt, ...)
    local fh = io.open(vim.fn.stdpath("log") .. "/lvim-player.log", "a")
    if fh then
        fh:write(os.date("%H:%M:%S "), ok and line or fmt, "\n")
        fh:close()
    end
end
M.log = log

--- The terminal's device (`/dev/pts/N`), as lvim-image finds it: the pictures are written there, past Neovim.
---@return string?
local function tty()
    if tty_path == nil then
        local h = io.popen("tty 2>/dev/null")
        local p = h and h:read("*l")
        if h then
            h:close()
        end
        tty_path = (p and p:match("^/dev/") and p) or false
    end
    return tty_path or nil
end

--- Can the picture be shown: kitty's placeholders in this terminal (lvim-image knows), not under tmux (its passthrough is not
--- spoken here yet)?
---@return boolean
local function can_picture()
    if vim.env.TMUX then
        return false
    end
    local ok, t = pcall(require, "lvim-image.terminal")
    return ok and t.capabilities().placeholders == true
end

local function cell_px()
    local ok, t = pcall(require, "lvim-image.terminal")
    local c = ok and t.cell_size() or { w = 10, h = 20 }
    return { c.w, c.h }
end

local next_seq = 0
--- A kitty image id (24 bits: it is the colour of the cells): lvim-image's, so that it never meets one of its pictures.
---@return integer
local function new_id()
    local ok, k = pcall(require, "lvim-image.protocols.kitty")
    if ok and k.next_id then
        return k.next_id()
    end
    next_seq = next_seq + 1
    return 0xA1C000 + next_seq % 0x3FF
end

local DIA
--- The placeholder cell for (row, col) of a picture.
local function cell(row, col)
    if not DIA then
        local ok, pl = pcall(require, "lvim-image.placement")
        DIA = ok and pl._diacritics or {}
    end
    local function d(i)
        local c = DIA[math.min(i + 1, #DIA)]
        return c and vim.fn.nr2char(c) or ""
    end
    return vim.fn.nr2char(0x10EEEE) .. d(row) .. d(col)
end

-- ── colours ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────

--- The first of `groups` that has `attr` (fg / bg), as #rrggbb.
local function colour(groups, attr, default)
    for _, g in ipairs(groups) do
        local ok, h = pcall(api.nvim_get_hl, 0, { name = g, link = false })
        local v = ok and h and h[attr]
        if v then
            return ("#%06x"):format(v)
        end
    end
    return default
end

local function colours()
    return {
        played = colour({ "LvimPlayerPlayed", "DiagnosticInfo", "Function" }, "fg", "#56b6c2"),
        rest = colour({ "LvimPlayerRest", "LineNr", "Comment" }, "fg", "#5c6370"),
        text = colour({ "LvimUiPeekNormal", "NormalFloat", "Normal" }, "fg", "#d8dee9"),
        dim = colour({ "LvimUiPeekCounter", "Comment" }, "fg", "#7f848e"),
        panel = colour({ "LvimUiPeekNormal", "NormalFloat", "Normal" }, "bg", "#1e222a"),
        key_fg = colour({ "LvimUiFooterKey" }, "fg", "#1e222a"),
        key_bg = colour({ "LvimUiFooterKey" }, "bg", "#56b6c2"),
    }
end

local ns = api.nvim_create_namespace("lvim-player")

local function clock(s)
    s = math.max(0, math.floor(s or 0))
    if s >= 3600 then
        return ("%d:%02d:%02d"):format(math.floor(s / 3600), math.floor(s / 60) % 60, s % 60)
    end
    return ("%d:%02d"):format(math.floor(s / 60), s % 60)
end

-- ── the player ───────────────────────────────────────────────────────────────────────────────────────────────────────────────────

---@class lvim-player.Session
local S = {}
S.__index = S

--- The keys, the same as in lvc and lfz (and in the Bulgarian phonetic layout): (keys, act, n, label for the hint row).
local KEYS = {
    { { "<Space>", "p", "п" }, "toggle", nil },
    { { "h", "х", "<Left>" }, "seek", -5 },
    { { "l", "л", "<Right>" }, "seek", 5 },
    { { "H", "Х" }, "seek", -30 },
    { { "L", "Л" }, "seek", 30 },
    { { "j", "й", "<Down>", "-" }, "volume", -0.05 },
    { { "k", "к", "<Up>", "+", "=" }, "volume", 0.05 },
    { { "0" }, "start", nil },
    { { "f", "ф" }, "fullscreen", nil },
    { { "x", "ь", "s", "с" }, "stop", nil },
}

--- The hints of the keys row: (key, what it does).
function S:hints()
    local playing = self.state and not self.state.paused and not self.state.ended
    local h = {
        { "space", playing and "pause" or "play" },
        { "h/l", "∓5 s" },
        { "H/L", "∓30 s" },
        { "j/k", "volume" },
        { "0", "start" },
    }
    if self.video then
        h[#h + 1] = { "f", "full screen" }
    end
    h[#h + 1] = { "x", "stop" }
    h[#h + 1] = { "q", "close" }
    return h
end

function S:send(t)
    if self.job then
        pcall(vim.fn.chansend, self.job, vim.json.encode(t) .. "\n")
    end
end

--- The float's size: the anchor window's.
function S:size()
    local w, h = api.nvim_win_get_width(self.anchor), api.nvim_win_get_height(self.anchor)
    -- its winbar too: the player takes the whole window
    local info = vim.fn.getwininfo(self.anchor)[1] or {}
    return math.max(10, w), math.max(3, h + (tonumber(info.winbar) or 0))
end

--- Is there a border on side `i` of a float (`2` top, `8` left, as `nvim_open_win`'s border list): 1 or 0.
---@param cfg table?
---@param i integer
---@return integer
local function edge(cfg, i)
    local b = type(cfg) == "table" and cfg.relative ~= "" and cfg.border or nil
    if type(b) ~= "table" or #b == 0 then
        return (type(b) == "string" and b ~= "none" and b ~= "") and 1 or 0
    end
    local c = b[(i - 1) % #b + 1]
    if type(c) == "table" then
        c = c[1]
    end
    return (c and c ~= "") and 1 or 0
end

--- Where the float goes: over the whole anchor (its winbar too), in the editor's cells. `relative = "win"` is not used: the
--- anchor may be a float inside another (a panel of lvim-commander's frame), and there that puts the player rows away from it.
---@return table
function S:place()
    local pos = vim.fn.win_screenpos(self.anchor)
    local info = vim.fn.getwininfo(self.anchor)[1] or {}
    local ok, cfg = pcall(api.nvim_win_get_config, self.anchor)
    local z = ok and tonumber(cfg.zindex) or 50
    return {
        relative = "editor",
        -- a float's position is its border's corner: the text starts past the border's top row and left column
        row = math.max(0, (pos[1] or 1) - 1 + edge(cfg, 2)),
        col = math.max(0, (pos[2] or 1) - 1 + edge(cfg, 8)),
        width = self.w,
        height = self.h,
        zindex = math.max(60, z + 10),
    }
end

--- The rows: the picture (or the name of a sound), the keys, the bar.
function S:layout()
    local w, h = self:size()
    -- the host's own bar says the keys (`on_keys`): no row of them here
    local hint_row = not self.on_keys and h >= 6
    self.w, self.h = w, h
    self.area_rows = h - 1 - (hint_row and 1 or 0)
    self.hint_row = hint_row
    -- the bar: the mark, the line, the time, the volume
    local dur = self.state and self.state.duration or 0
    local tw = #(clock(dur) .. " / " .. clock(dur))
    self.bar_cols = math.max(4, w - 3 - 2 - tw - 2 - 4 - 1)
end

function S:render()
    if not api.nvim_buf_is_valid(self.buf) then
        return
    end
    -- the host's bar: told the keys again when they change (space: play ⇄ pause)
    if self.on_keys and not self.closed then
        local hs = self:hints()
        local sig = table.concat(vim.tbl_map(function(x)
            return x[1] .. x[2]
        end, hs), "|")
        if sig ~= self.keys_sig then
            self.keys_sig = sig
            pcall(self.on_keys, hs)
        end
    end
    local lines, marks = {}, {}
    local w = self.w
    -- the picture, centred in its rows; a sound: its name in the middle
    local pc, pr = self.pic_cols, self.pic_rows
    local top = (self.video and pc and self.can) and math.floor((self.area_rows - pr) / 2) or 0
    local left = (self.video and pc and self.can) and math.floor((w - pc) / 2) or 0
    for r = 0, self.area_rows - 1 do
        if self.video and pc and self.can and r >= top and r < top + pr then
            local parts = {}
            for c = 0, pc - 1 do
                parts[#parts + 1] = cell(r - top, c)
            end
            local pad = string.rep(" ", left)
            lines[#lines + 1] = pad .. table.concat(parts)
            marks[#marks + 1] = { #lines - 1, #pad, #lines[#lines], "LvimPlayerImage" .. self.image }
        elseif r == math.floor(self.area_rows / 2) and not (self.video and self.can) then
            local name = (self.video and "󰕧 " or "󰎆 ") .. vim.fn.fnamemodify(self.path, ":t")
            local pad = math.max(0, math.floor((w - vim.fn.strdisplaywidth(name)) / 2))
            lines[#lines + 1] = string.rep(" ", pad) .. name
            marks[#marks + 1] = { #lines - 1, pad, #lines[#lines], "LvimPlayerName" }
        else
            lines[#lines + 1] = ""
        end
    end
    -- the keys, centred: a key on its ground, then what it does
    if self.hint_row then
        local parts, hl, x = {}, {}, 0
        for _, k in ipairs(self:hints()) do
            local key, lab = " " .. k[1] .. " ", " " .. k[2] .. "  "
            parts[#parts + 1] = key .. lab
            hl[#hl + 1] = { x, x + #key, "LvimUiFooterKey" }
            hl[#hl + 1] = { x + #key, x + #key + #lab, "LvimUiFooterLabel" }
            x = x + #key + #lab
        end
        local text = table.concat(parts)
        local pad = math.max(0, math.floor((w - vim.fn.strdisplaywidth(text)) / 2))
        lines[#lines + 1] = string.rep(" ", pad) .. text
        for _, m in ipairs(hl) do
            marks[#marks + 1] = { #lines - 1, pad + m[1], pad + m[2], m[3] }
        end
    end
    -- the bar
    local st = self.state or {}
    if self.error then
        lines[#lines + 1] = " ✗ " .. self.error
        marks[#marks + 1] = { #lines - 1, 0, #lines[#lines], "LvimPlayerError" }
    else
        local mark = st.ended and "■" or (st.paused ~= false and "‖" or "▶")
        local dur = st.duration
        local time = dur and (clock(st.pos) .. " / " .. clock(dur)) or clock(st.pos)
        local vol = ("%3d%%"):format(math.floor((st.volume or M.config.volume) * 100 + 0.5))
        local line, bar = " " .. mark .. " ", {}
        local hl = { { 0, #line, "LvimPlayerMark" } }
        if self.can then
            for c = 0, self.bar_cols - 1 do
                bar[#bar + 1] = cell(0, c)
            end
        else
            -- no pictures: the line in cells
            local n = dur and dur > 0 and math.floor(self.bar_cols * math.min(1, (st.pos or 0) / dur) + 0.5) or 0
            bar[1] = string.rep("━", n)
            bar[2] = string.rep("─", self.bar_cols - n)
        end
        local b0 = #line
        line = line .. table.concat(bar)
        if self.can then
            hl[#hl + 1] = { b0, #line, "LvimPlayerImage" .. self.bar }
        else
            hl[#hl + 1] = { b0, b0 + #bar[1], "LvimPlayerPlayed" }
            hl[#hl + 1] = { b0 + #bar[1], #line, "LvimPlayerRest" }
        end
        local t0 = #line + 2
        line = line .. "  " .. time
        hl[#hl + 1] = { t0, #line, "LvimPlayerTime" }
        local v0 = #line + 2
        line = line .. "  " .. vol
        hl[#hl + 1] = { v0, #line, "LvimPlayerVolume" }
        lines[#lines + 1] = line
        for _, m in ipairs(hl) do
            marks[#marks + 1] = { #lines - 1, m[1], m[2], m[3] }
        end
    end
    vim.bo[self.buf].modifiable = true
    api.nvim_buf_set_lines(self.buf, 0, -1, false, lines)
    vim.bo[self.buf].modifiable = false
    api.nvim_buf_clear_namespace(self.buf, ns, 0, -1)
    for _, m in ipairs(marks) do
        pcall(api.nvim_buf_set_extmark, self.buf, ns, m[1], m[2], { end_col = m[3], hl_group = m[4], priority = 200 })
    end
end

--- Show the float that waited for the first picture.
function S:reveal()
    if not self.waiting or self.closed then
        return
    end
    self.waiting = false
    if self.win and api.nvim_win_is_valid(self.win) then
        pcall(api.nvim_win_set_config, self.win, { hide = false })
    end
end

function S:on_event(e)
    if e.event == "shown" then
        self:reveal()
    elseif e.event == "opened" then
        self.video = e.video == true
        self.pic_cols, self.pic_rows = e.cols, e.rows
    elseif e.event == "state" then
        local had = self.state and self.state.duration
        self.state = e
        self.error = e.error ~= vim.NIL and e.error or nil
        -- the time's width is known now: the line takes the rest
        if not had and e.duration and e.duration ~= vim.NIL then
            local before = self.bar_cols
            self:layout()
            if self.bar_cols ~= before then
                self:send({ cmd = "resize", cols = self.w, rows = self.area_rows, bar_cols = self.bar_cols })
            end
        end
        if e.duration == vim.NIL then
            self.state.duration = nil
        end
    elseif e.event == "error" then
        self.error = tostring(e.message)
        log("error: %s", self.error)
        self:reveal()
    elseif e.event == "stopped" then
        return self:close("stopped")
    end
    self:render()
end

function S:act(what, n)
    self.error = nil
    self:send({ cmd = "act", act = what, n = n })
end

--- The anchor window moved or changed size: the float follows, the player is told the new cells.
function S:follow()
    if not (api.nvim_win_is_valid(self.anchor) and api.nvim_win_is_valid(self.win)) then
        return self:close("the window is gone")
    end
    local w, h = self:size()
    local was = self.at
    self.w, self.h = w, h
    local at = self:place()
    if was and w == was.width and h == was.height and at.row == was.row and at.col == was.col then
        return
    end
    self.at = at
    api.nvim_win_set_config(self.win, at)
    self:layout()
    self:send({ cmd = "resize", cols = self.w, rows = self.area_rows, bar_cols = self.bar_cols })
    self:render()
end

---@param why string?
function S:close(why)
    if self.closed then
        return
    end
    self.closed = true
    log("close: %s", why or "?")
    if self.job then
        self:send({ cmd = "quit" })
        local job = self.job
        vim.defer_fn(function()
            pcall(vim.fn.jobstop, job)
        end, 1500)
        self.job = nil
    end
    pcall(api.nvim_del_augroup_by_id, self.group)
    if api.nvim_win_is_valid(self.win) then
        pcall(api.nvim_win_close, self.win, true)
    end
    if self.back and api.nvim_win_is_valid(self.back) then
        pcall(api.nvim_set_current_win, self.back)
    end
    if M.current == self then
        M.current = nil
    end
    if self.on_close then
        pcall(self.on_close)
    end
end

function S:bind()
    local o = { buffer = self.buf, nowait = true, silent = true }
    for _, k in ipairs(KEYS) do
        for _, key in ipairs(k[1]) do
            vim.keymap.set("n", key, function()
                self:act(k[2], k[3])
            end, o)
        end
    end
    for _, key in ipairs({ "q", "щ", "<Esc>", "<C-]>" }) do
        vim.keymap.set("n", key, function()
            self:close("key " .. key)
        end, o)
    end
end

--- Play `opts.path` over window `opts.win`; the float takes the focus (its keys are the player's), `q` / `Esc` close it.
---   opts = { win, path, paused?, volume?, on_close?, on_keys? }   on_keys(hints): the host's bar shows the keys instead of a row in the
---   float ({ { key, what }, … }, again whenever they change)   (tests: tty = a file for the terminal, output = "silent", picture = true)
---@param opts table
---@return lvim-player.Session?
function M.open(opts)
    if M.current then
        M.current:close("another file")
    end
    if not M.available() then
        log("open %s: `%s` is not on PATH", opts.path, M.config.program)
        vim.notify("lvim-player: `" .. M.config.program .. "` is not on PATH", vim.log.levels.WARN)
        return nil
    end
    local dev = opts.tty or tty()
    if not dev then
        log("open %s: no terminal device", opts.path)
        vim.notify("lvim-player: no terminal to play in", vim.log.levels.WARN)
        return nil
    end
    local anchor = opts.win or api.nvim_get_current_win()
    local self = setmetatable({
        anchor = anchor,
        back = api.nvim_get_current_win(),
        path = vim.fn.fnamemodify(opts.path, ":p"),
        can = opts.picture == nil and can_picture() or opts.picture == true,
        image = new_id(),
        bar = new_id(),
        on_close = opts.on_close,
        on_keys = opts.on_keys,
        video = M.kind(opts.path) == "video",
    }, S)
    self:layout()
    log("open %s: tty %s, win %d (%dx%d), pictures %s, ZELLIJ %s, TMUX %s", self.path, dev, anchor, self.w, self.h, tostring(self.can),
        tostring(vim.env.ZELLIJ), tostring(vim.env.TMUX))
    self.buf = api.nvim_create_buf(false, true)
    vim.bo[self.buf].bufhidden = "wipe"
    vim.bo[self.buf].filetype = "lvim-player"
    -- no cursor over the picture (lvim-utils hides it while this buffer is current; the buffer is wiped on close)
    pcall(function()
        require("lvim-utils.cursor").mark_hide_buffer(self.buf, true)
    end)
    self.at = self:place()
    -- a video's float stays hidden (the keys are its already) till its first picture is on the terminal: what the
    -- window under it showed stays there meanwhile, not an empty place
    self.waiting = self.video and self.can
    self.win = api.nvim_open_win(self.buf, true, vim.tbl_extend("force", self.at, {
        style = "minimal",
        focusable = true,
        noautocmd = true,
        hide = self.waiting or nil,
    }))
    if self.waiting then
        -- in case no picture comes (a broken file, a slow disk): shown anyway
        vim.defer_fn(function()
            self:reveal()
        end, M.config.reveal_ms or 1500)
    end
    vim.wo[self.win].winhighlight = "Normal:LvimPlayerNormal,NormalFloat:LvimPlayerNormal"
    vim.wo[self.win].wrap = false
    -- the cells of a picture: its id in the colour, nothing else mixed in
    for _, id in ipairs({ self.image, self.bar }) do
        api.nvim_set_hl(0, "LvimPlayerImage" .. id, { fg = id, nocombine = true })
    end
    self:bind()
    local buf_lines = {}
    self.job = vim.fn.jobstart({ M.config.program, "--serve" }, {
        on_stdout = function(_, data)
            -- lines may come in pieces: the last one goes with the next chunk
            buf_lines[#buf_lines + 1] = data[1]
            local first = table.concat(buf_lines)
            buf_lines = {}
            local all = { first }
            for i = 2, #data do
                all[#all + 1] = data[i]
            end
            buf_lines[1] = table.remove(all)
            vim.schedule(function()
                for _, l in ipairs(all) do
                    local ok, e = pcall(vim.json.decode, l)
                    if ok and type(e) == "table" and not self.closed then
                        self:on_event(e)
                    end
                end
            end)
        end,
        on_stderr = function(_, data)
            local t = table.concat(data, "\n")
            if t:match("%S") then
                log("stderr: %s", t)
            end
        end,
        on_exit = function(_, code)
            log("the program ended: %d", code)
            vim.schedule(function()
                self.job = nil
                self:close("the program ended (" .. code .. ")")
            end)
        end,
    })
    if self.job <= 0 then
        self.job = nil
        self:close("the program did not start")
        vim.notify("lvim-player: cannot start " .. M.config.program, vim.log.levels.ERROR)
        return nil
    end
    self:send({
        cmd = "open",
        path = self.path,
        tty = dev,
        cols = self.w,
        rows = self.area_rows,
        cell = cell_px(),
        image = self.image,
        bar = self.bar,
        bar_cols = self.can and self.bar_cols or 0,
        frames = self.can,
        paused = opts.paused == true,
        volume = opts.volume or M.config.volume,
        colors = colours(),
        output = opts.output,
    })
    self.group = api.nvim_create_augroup("lvim-player-" .. self.buf, { clear = true })
    api.nvim_create_autocmd({ "WinResized", "VimResized" }, {
        group = self.group,
        callback = function()
            self:follow()
        end,
    })
    api.nvim_create_autocmd("WinClosed", {
        group = self.group,
        callback = function(a)
            if tonumber(a.match) == self.anchor or tonumber(a.match) == self.win then
                vim.schedule(function()
                    self:close("window " .. a.match .. " closed")
                end)
            end
        end,
    })
    -- the focus went elsewhere (a click on another window): the player goes
    api.nvim_create_autocmd("WinLeave", {
        group = self.group,
        buffer = self.buf,
        callback = function()
            vim.schedule(function()
                self:close("the focus left (to window " .. api.nvim_get_current_win() .. ")")
            end)
        end,
    })
    self:render()
    M.current = self
    return self
end

--- The colours of the bar's text: linked to the theme's, overridable.
local function highlights()
    local set = function(name, link)
        api.nvim_set_hl(0, name, { link = link, default = true })
    end
    set("LvimPlayerNormal", "LvimUiPeekNormal")
    set("LvimPlayerMark", "LvimUiPeekNormal")
    set("LvimPlayerName", "LvimUiPeekFileIcon")
    set("LvimPlayerTime", "LvimUiPeekNormal")
    set("LvimPlayerVolume", "LvimUiPeekCounter")
    set("LvimPlayerPlayed", "DiagnosticInfo")
    set("LvimPlayerRest", "LineNr")
    set("LvimPlayerError", "DiagnosticError")
end
highlights()
api.nvim_create_autocmd("ColorScheme", { callback = highlights })

return M
