-- In-player chat for syncplay-rs, like the official client's syncplayintf.lua.
--
-- syncplay-rs writes this file out and starts mpv with --script=<it>.
--   * Enter opens a chat prompt (needs mpv 0.38+ for mp.input). The text goes
--     back to syncplay-rs as `script-message syncplay-rs-chat-send <text>`,
--     which reaches it over the IPC connection as a client-message event.
--   * syncplay-rs sends `script-message syncplay-rs-chat-show <from> <text>`
--     for every chat message; they're listed bottom-left and fade out.
-- Rebind the prompt in input.conf with `script-binding syncplay_rs_chat/chat`.

local mp = require 'mp'
local options = require 'mp.options'
local has_input, input = pcall(require, 'mp.input')

local opts = {
    -- Off when chatInputEnabled is False in syncplay.ini.
    input = true,
    -- Seconds a message stays on screen, and how many are shown at once.
    timeout = 15,
    lines = 8,
}
options.read_options(opts, 'syncplay_rs_chat')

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

local function render()
    local now = mp.get_time()
    while #messages > 0 and now - messages[1].at > opts.timeout do
        table.remove(messages, 1)
    end
    -- The prompt shows the history itself, at the same spot.
    if typing or #messages == 0 then
        overlay:remove()
    else
        local out = {}
        for _, m in ipairs(messages) do
            -- ASS colours are &HBBGGRR&: a light amber name, white text.
            out[#out + 1] = '{\\c&H7FD8FF&}' .. ass_escape('<' .. m.from .. '>')
                .. '{\\c&HFFFFFF&} ' .. ass_escape(m.text)
        end
        -- Scaled to a 720-line canvas; bottom-left, clear of the OSC bar and
        -- above where subtitles usually sit. Lines stack upwards.
        overlay.data = '{\\an1\\pos(24,610)\\fs24\\bord1.6\\shad0}'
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

mp.register_script_message('syncplay-rs-chat-show', function(from, text)
    local m = { at = mp.get_time(), from = from or '?', text = text or '' }
    messages[#messages + 1] = m
    while #messages > opts.lines do
        table.remove(messages, 1)
    end
    if typing and input.log then
        input.log(plain(m))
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

if opts.input then
    mp.add_key_binding('ENTER', 'chat', open_prompt)
    mp.add_key_binding('KP_ENTER', 'chat-kp', open_prompt)
end
