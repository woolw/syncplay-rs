-- In-player chat for syncplay-rs, like the official client's syncplayintf.lua.
--
-- syncplay-rs writes this file out and starts mpv with --script=<it>.
--   * Enter opens a chat prompt (needs mpv 0.38+ for mp.input). The text goes
--     back to syncplay-rs as `script-message syncplay-rs-chat-send <text>`,
--     which reaches it over the IPC connection as a client-message event.
--   * syncplay-rs sends `script-message syncplay-rs-chat-show <from> <text>`
--     for every chat message. In chatroom mode they're listed bottom-left and
--     fade out; in scrolling mode each one slides across the top of the screen.
-- Rebind the prompt in input.conf with `script-binding syncplay_rs_chat/chat`.

local mp = require 'mp'
local options = require 'mp.options'
local has_input, input = pcall(require, 'mp.input')

local opts = {
    -- Off when chatInputEnabled is False in syncplay.ini.
    input = true,
    -- Off when chatOutputEnabled is False: syncplay-rs then shows chat as
    -- plain OSD text instead of sending it here.
    output = true,
    -- chatOutputMode in syncplay.ini: 'chatroom' or 'scrolling'.
    mode = 'chatroom',
    -- Seconds a message stays in the list (and the prompt's history), and how
    -- many are kept. In scrolling mode `lines` is the number of rows used.
    timeout = 15,
    lines = 8,
    -- Scrolling mode: seconds a message takes to cross the screen.
    scroll_time = 8,
}
options.read_options(opts, 'syncplay_rs_chat')
local scrolling = opts.mode:lower() == 'scrolling'

-- Everything is laid out on a canvas 720 units high.
local CANVAS_H = 720
local STYLE = '\\fs24\\bord1.6\\shad0'
local ROW_H = 30
local SCROLL_TOP = 16
-- Space kept between two messages on the same scrolling row.
local SCROLL_GAP = 48

local messages = {} -- { at = mp.get_time(), from = ..., text = ... }
local typing = false
local overlay = mp.create_osd_overlay('ass-events')
local expire_timer

-- Same escaping as mpv's console.lua: text must never turn into ASS tags.
local function ass_escape(s)
    s = s:gsub('\\', '\\\239\187\191')
    s = s:gsub('{', '\\{')
    s = s:gsub('}', '\\}')
    s = s:gsub('\n', ' ')
    s = s:gsub('^ ', '\\h')
    return s
end

local function plain(m)
    return '<' .. m.from .. '> ' .. m.text
end

-- ASS colours are &HBBGGRR&: a light amber name, white text.
local function styled(m)
    return '{\\c&H7FD8FF&}' .. ass_escape('<' .. m.from .. '>')
        .. '{\\c&HFFFFFF&} ' .. ass_escape(m.text)
end

local function render()
    local now = mp.get_time()
    while #messages > 0 and now - messages[1].at > opts.timeout do
        table.remove(messages, 1)
    end
    -- The prompt shows the history itself, at the same spot. Scrolling mode
    -- keeps `messages` only as that history.
    if scrolling or not opts.output or typing or #messages == 0 then
        overlay:remove()
    else
        local out = {}
        for _, m in ipairs(messages) do
            out[#out + 1] = styled(m)
        end
        -- Bottom-left, clear of the OSC bar and above where subtitles
        -- usually sit. Lines stack upwards.
        overlay.data = '{\\an1\\pos(24,610)' .. STYLE .. '}'
            .. table.concat(out, '\\N')
        overlay:update()
    end
    if expire_timer then
        expire_timer:kill()
        expire_timer = nil
    end
    if #messages > 0 then
        local wait = math.max(0.1, messages[1].at + opts.timeout - now)
        expire_timer = mp.add_timeout(wait, render)
    end
end

-- Scrolling mode. mpv's OSD doesn't play ASS animations like \move, so a
-- timer moves the messages along while any are on screen.
local flying = {} -- { at = ..., ass = ..., w = width, row = ... }
local scroll_overlay = mp.create_osd_overlay('ass-events')
local measure = mp.create_osd_overlay('ass-events')
measure.hidden = true
measure.compute_bounds = true
local scroll_timer

-- The canvas width that keeps text unstretched in the current window.
local function canvas_w()
    local w, h = mp.get_osd_size()
    if not w or not h or w <= 0 or h <= 0 then
        return CANVAS_H * 16 / 9
    end
    return CANVAS_H * w / h
end

local function width_of(ass, text)
    measure.res_x = math.floor(canvas_w())
    measure.res_y = CANVAS_H
    measure.data = '{\\an7\\pos(0,0)' .. STYLE .. '}' .. ass
    local b = measure:update()
    if b and b.x0 and b.x1 then
        return b.x1 - b.x0
    end
    -- No bounds (no window yet): guess from the characters, wide for CJK.
    local w = 0
    for ch in text:gmatch('[%z\1-\127\194-\244][\128-\191]*') do
        w = w + (#ch >= 3 and 24 or 13)
    end
    return w
end

local function speed(cw)
    return cw / math.max(1, opts.scroll_time)
end

local function x_of(m, now, cw)
    return cw - speed(cw) * (now - m.at)
end

local function render_scroll()
    local now = mp.get_time()
    local cw = canvas_w()
    local keep, out = {}, {}
    for _, m in ipairs(flying) do
        local x = x_of(m, now, cw)
        if x + m.w > 0 then
            keep[#keep + 1] = m
            local y = SCROLL_TOP + (m.row - 1) * ROW_H
            out[#out + 1] = string.format('{\\an7\\pos(%.1f,%d)%s}', x, y, STYLE) .. m.ass
        end
    end
    flying = keep
    if #flying == 0 then
        scroll_overlay:remove()
        if scroll_timer then
            scroll_timer:kill()
        end
        return
    end
    scroll_overlay.res_x = math.floor(cw)
    scroll_overlay.res_y = CANVAS_H
    scroll_overlay.data = table.concat(out, '\n')
    scroll_overlay:update()
end

-- The first row whose last message has moved far enough in for this one to
-- follow it; all messages move at the same speed, so they never catch up.
-- When every row is busy, the one that frees up soonest.
local function pick_row(now, cw)
    local tails = {}
    for _, m in ipairs(flying) do
        local tail = x_of(m, now, cw) + m.w
        if not tails[m.row] or tail > tails[m.row] then
            tails[m.row] = tail
        end
    end
    local best, best_tail
    for row = 1, math.max(1, opts.lines) do
        local tail = tails[row] or -math.huge
        if tail <= cw - SCROLL_GAP then
            return row
        end
        if not best_tail or tail < best_tail then
            best, best_tail = row, tail
        end
    end
    return best
end

local function fly(m)
    local now = mp.get_time()
    local cw = canvas_w()
    local ass = styled(m)
    flying[#flying + 1] = {
        at = now,
        ass = ass,
        w = width_of(ass, plain(m)),
        row = pick_row(now, cw),
    }
    if not scroll_timer then
        scroll_timer = mp.add_periodic_timer(1 / 60, render_scroll)
    elseif not scroll_timer:is_enabled() then
        scroll_timer:resume()
    end
    render_scroll()
end

mp.register_script_message('syncplay-rs-chat-show', function(from, text)
    local m = { at = mp.get_time(), from = from or '?', text = text or '' }
    messages[#messages + 1] = m
    while #messages > opts.lines do
        table.remove(messages, 1)
    end
    if typing and input.log then
        input.log(plain(m))
    end
    if scrolling and opts.output then
        fly(m)
    end
    render()
end)

local function open_prompt()
    if not has_input then
        mp.osd_message('In-player chat needs mpv 0.38 or newer. Use the chat box in syncplay-rs.', 4)
        return
    end
    typing = true
    render()
    input.get({
        prompt = 'Chat: ',
        opened = function()
            if input.set_log then
                local log = {}
                for _, m in ipairs(messages) do
                    log[#log + 1] = plain(m)
                end
                input.set_log(log)
            end
        end,
        submit = function(text)
            if text:match('%S') then
                mp.commandv('script-message', 'syncplay-rs-chat-send', text)
            end
            input.terminate()
        end,
        closed = function()
            typing = false
            render()
        end,
    })
end

-- Without the bindings Enter does whatever mpv and input.conf make it do.
local function set_input(on)
    if on then
        mp.add_key_binding('ENTER', 'chat', open_prompt)
        mp.add_key_binding('KP_ENTER', 'chat-kp', open_prompt)
    else
        mp.remove_key_binding('chat')
        mp.remove_key_binding('chat-kp')
    end
end
set_input(opts.input)

-- Sent when chat settings change in syncplay-rs while mpv is open:
-- `script-message syncplay-rs-chat-config <input> <output> <mode>`, with
-- input and output as yes/no.
mp.register_script_message('syncplay-rs-chat-config', function(inp, outp, mode)
    local new_input = inp == 'yes'
    if new_input ~= opts.input then
        opts.input = new_input
        set_input(new_input)
    end
    opts.output = outp == 'yes'
    scrolling = (mode or ''):lower() == 'scrolling'
    if not scrolling or not opts.output then
        flying = {}
        render_scroll()
    end
    render()
end)
