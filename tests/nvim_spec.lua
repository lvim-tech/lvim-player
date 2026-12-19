-- The Neovim side (lua/lvim-player): run with `nvim --headless -u NONE -l tests/nvim_spec.lua <lvim-player binary> <video>`.
-- XDG_STATE_HOME should point into target/tmp (the player writes its log under stdpath("log")).
-- A file stands for the terminal's device, and no sound is played.
local bin, video = arg[1], arg[2]
vim.opt.rtp:prepend(vim.fn.getcwd())
local P = require("lvim-player")
P.setup({ program = bin })
local fails = 0
local function check(ok, what)
    if not ok then
        fails = fails + 1
        io.stderr:write("FAIL: " .. what .. "\n")
    else
        io.stdout:write("ok: " .. what .. "\n")
    end
end
assert(P.kind("a/b.MP4") == "video" and P.kind("x.flac") == "audio" and P.kind("x.txt") == nil)
vim.o.columns, vim.o.lines = 80, 24
local tty = vim.fn.tempname()
vim.fn.writefile({}, tty)
local closed = false
local s = P.open({ win = vim.api.nvim_get_current_win(), path = video, paused = false, tty = tty, output = "silent", picture = true,
    on_close = function() closed = true end })
check(s ~= nil, "it opens")
check(vim.api.nvim_win_get_config(s.win).hide == true, "the float waits hidden for the first picture")
check(vim.wait(3000, function() return vim.api.nvim_win_get_config(s.win).hide == false end, 10), "the float shows with the first picture")
check((vim.fn.getfsize(tty) or 0) > 0, "the picture went to the terminal before the float showed")
local function lines()
    return table.concat(vim.api.nvim_buf_get_lines(s.buf, 0, -1, false), "\n")
end
check(vim.wait(5000, function() return s.state and (s.state.pos or 0) >= 0.5 end, 20), "it plays (the state comes)")
check(vim.api.nvim_get_current_win() == s.win, "the float has the focus")
check(lines():find("0:00 / 0:04", 1, true) ~= nil, "the bar says the time: " .. lines():sub(-60))
check(lines():find("space  play", 1, true) == nil and lines():find(" space  pause ", 1, true) ~= nil, "space says pause while it plays")
check(lines():find(vim.fn.nr2char(0x10EEEE), 1, true) ~= nil, "the picture's cells are laid")
local sent = table.concat(vim.fn.readfile(tty, "b"), "\n")
check(sent:find("i=" .. s.image .. ",c=", 1, true) ~= nil, "its frames went to the terminal")
-- a key: pause
vim.api.nvim_feedkeys(" ", "x", false)
check(vim.wait(3000, function() return s.state.paused == true end, 20), "space pauses")
vim.api.nvim_feedkeys("k", "x", false)
check(vim.wait(3000, function() return math.abs((s.state.volume or 0) - 0.85) < 0.001 end, 20), "k is louder")
-- q closes: the float goes, the focus is back
vim.api.nvim_feedkeys("q", "x", false)
check(vim.wait(3000, function() return closed end, 20), "q closes")
check(not vim.api.nvim_win_is_valid(s.win), "the float is gone")
vim.wait(300)
os.exit(fails == 0 and 0 or 1)
