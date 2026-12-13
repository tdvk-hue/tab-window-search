-- Tab & Window Search on Hyprland / Omarchy.
-- Installed to ~/.config/hypr/tab-window-search.lua and loaded from hyprland.lua.

-- Both pop-ups are see-through, screen-sized overlays: no tiling, border or shadow.
o.window("^(local\\.ai\\.launcher|local\\.tab\\.search)$", {
  float = true,
  size = { "monitor_w", "monitor_h" },
  move = { 0, 0 },
  border_size = 0,
  rounding = 0,
  no_shadow = true,
  no_anim = true,
  no_dim = true,
})

local tabs = "gdbus call --session --dest local.tab.search --object-path /local/tab/search --method org.freedesktop.Application.Activate {}"

-- AI Launcher: Super+Alt+A and the Copilot key. It sends Super+Shift+F23, which
-- xkb names XF86Assistant at that level, so it is bound by key code (201).
o.bind("SUPER + ALT + A", "AI Launcher", "ai-launcher")
-- Omarchy binds this key to its own menu, so replace that instead of adding to it.
o.rebind("SUPER + SHIFT + code:201", "AI Launcher", "ai-launcher")
-- Tab search: Super+Shift+A (was Omarchy's ChatGPT shortcut; ChatGPT is in the
-- AI Launcher) and the laptop's Settings key (XF86Launch1).
o.rebind("SUPER + SHIFT + A", "Tab search", tabs)
o.bind("XF86Launch1", "Tab search", tabs)

-- Keep the launcher loaded so it opens instantly.
-- Video-only, in place: Super+Ctrl+F hides the window's own bars and, on
-- YouTube, lets the video fill the window where it sits. Again to go back.
-- (Replaces Omarchy's "Tiled full screen" on the same keys, which does the
-- first half only.)
o.rebind("SUPER + CTRL + F", "Video only, in place", "video-in-window")

hl.on("hyprland.start", function()
  hl.exec_cmd("ai-launcher --background")
  hl.exec_cmd("tab-search-ui --background")
end)
