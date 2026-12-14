<p align="center">
  <img src="docs/sharpii/logo.svg" alt="Sharpii logo" width="160">
</p>

# Sharpii

Sharpii started with the dream of having a lightweight .NET IDE/editor that's decent to use. After using rider and VS for some time, I can't accept that writing code takes that much resources all the time.

The alternative is to just use VS Code, but it never felt good or right; Like it's on purpose built to annoy you with a slop and incomplete experience.

For many years, [Zed](https://zed.dev/) was the ideal editor for me, but again .NET on anything that's not VS or Rider feels weird. Thanks to some AI Slop I was able to bring some of that .NET and Rider experience into Zed, that already have one of the best and most solid developer experiences; I hope that one day Zed has an UI plugin to bring this into the default Zed experience.

The other major roadblock was the debugger, thanks to [SharpDbg](https://github.com/MattParkerDev/sharpdbg) and a touch of AI I got most of the .NET debugging experience working.

Finally, Sharpii comes with a brazillian accent and familiar .NET tooling: a solution explorer, a test explorer, a debugger, NuGet, project templates and search across a solution. Everything else is Zed, currently v1.32.0.

It is a personal project and is not affiliated with Zed Industries.

![Solution explorer](docs/sharpii/solution-explorer.png)

## Install

Sharpii runs on macOS with Apple Silicon and on Windows x64. There is no Intel Mac or Linux build yet.

### Windows

> [!WARNING]
> The installer is not code signed. Windows SmartScreen warns about it; choose "More info", then "Run anyway".

1. Download `Sharpii-<version>-x86_64.exe` from the [releases](https://github.com/matheuswanted/Sharpii/releases) and run it. It installs for your user only and does not replace Zed.
2. Install the [.NET SDK](https://dotnet.microsoft.com/download). Builds, tests, templates and the debugger use it.
3. Open Sharpii and install the C# extension (Extensions, search "C#"). It provides the Roslyn language server.
4. The installer adds the `sharpii` command to your PATH. Then `sharpii path\to\solution` opens a folder.

The debugger (SharpDbg) is installed with the app; there is nothing else to install for it.

Sharpii shares Zed's settings folder (`%APPDATA%\Zed`), so your Zed settings, keymap and extensions apply.

### macOS

> [!WARNING]
> The macOS app is not signed with an Apple Developer ID and is not notarized. macOS refuses to open it until you allow it yourself (step 3).

1. Download `Sharpii-<version>-aarch64.dmg` from the [releases](https://github.com/matheuswanted/Sharpii/releases).
2. Open the file and drag Sharpii to Applications.
3. Allow the unsigned app once, in either way:
   - Run `xattr -dr com.apple.quarantine /Applications/Sharpii.app` in a terminal.
   - Or open Sharpii, dismiss the warning, then go to System Settings > Privacy & Security and choose "Open Anyway".
4. Install the [.NET SDK](https://dotnet.microsoft.com/download). Builds, tests, templates and the debugger use it.
5. Open Sharpii and install the C# extension (Extensions, search "C#"). It provides the Roslyn language server.
6. Optional: choose Sharpii > Install CLI in the menu to get the `sharpii` command. Then `sharpii path/to/solution` opens a folder.

The debugger (SharpDbg) is inside the app; there is nothing else to install for it.

Sharpii shares Zed's settings folder (`~/.config/zed`), so your Zed settings, keymap and extensions apply.

## .NET tooling

### Solution explorer

The project panel reads `.sln` and `.slnx` files and shows solution folders, projects and their dependencies instead of the folder tree.

- Add an existing project, remove a project, add and remove solution folders.
- Build, rebuild, clean and restore from a project or the solution.
- Run and debug a project from its launch profiles (`launchSettings.json`).
- New class, interface, record, struct and enum with the namespace filled in.
- Update namespaces after moving files.

### Search Everywhere

Press Shift twice to search types, symbols, files and HTTP endpoints of the solution in one place.

![Search Everywhere](docs/sharpii/search-everywhere.png)

### Test explorer

- Lists tests from source before the first build, then from the build.
- Run and debug a test, a class, a project or everything, from the panel, from code lenses or from the right-click menu.
- Failures show expected and actual values, the stack trace with links, and the test output.
- Works with VSTest and with the Microsoft Testing Platform (xunit v3).

![Test explorer](docs/sharpii/tests.png)

### Debugger

[SharpDbg](https://github.com/MattParkerDev/sharpdbg) ships inside the app. netcoredbg can be selected with the `debugger.dotnet_adapter` setting.

- Breakpoints, stepping, variables with types, watches, pinned members and exception details.
- Hover a variable to inspect it; values are shown inline in the editor.
- Set Next Statement, and drag the execution arrow or a breakpoint to another line.

![Debugger](docs/sharpii/debugger.png)

### NuGet

Browse, install, update and remove packages for one project or the whole solution.

![NuGet](docs/sharpii/nuget.png)

### New Project and New Solution

Create projects and solutions from the installed `dotnet new` templates.

![New Project](docs/sharpii/new-project.png)

### Also

- Build output and build problems panels; build errors appear in the diagnostics panel.
- HTTP endpoints: find an endpoint by route, and click the URL of an `HttpClient` call to go to its handler.
- Roslyn refactorings and Fix All in the right-click menu, Organize Imports, built-in C# snippets.
- Source-generated files open as read-only buffers.

## Theme, icons and font

Sharpii uses Zed's themes and extensions. This is the setup I use:

- Theme: [Catppuccin](https://github.com/catppuccin/zed) (Mocha). Extensions > search "Catppuccin".
- Icons: [Catppuccin Icons](https://github.com/catppuccin/zed-icons). Extensions > search "Catppuccin Icons".
- Font: [Maple Mono NF](https://github.com/subframe7536/maple-font).

![Sharpii with Catppuccin Mocha and Maple Mono](docs/sharpii/theme.png)

The matching part of `settings.json`, with the font sizes and the syntax colours I override on Catppuccin Mocha (italic parameters, mint methods, lilac enums):

```json
{
  "theme": {
    "mode": "dark",
    "light": "One Light",
    "dark": "Catppuccin Mocha"
  },
  "icon_theme": {
    "mode": "light",
    "light": "Catppuccin Mocha",
    "dark": "Catppuccin Macchiato"
  },
  "buffer_font_family": "Maple Mono NF",
  "buffer_font_fallbacks": [
    "Maple Mono NF",
    "JetBrainsMono Nerd Font Mono",
    "Menlo",
    "Monaco",
    "Courier New"
  ],
  "buffer_font_weight": 400.0,
  "buffer_font_size": 13.0,
  "ui_font_size": 16,
  "agent_ui_font_family": "Maple Mono NF",
  "agent_ui_font_size": 15.0,
  "theme_overrides": {
    "Catppuccin Mocha": {
      "syntax": {
        "variable.parameter": {
          "color": "#CDD6F4",
          "font_style": "italic"
        },
        "function.method": {
          "color": "#93E2D5"
        },
        "enum": {
          "color": "#E2BFFF"
        },
        "enum.value": {
          "color": "#E2BFFF"
        }
      }
    }
  }
}
```

## Building

Sharpii builds like Zed: see [Building Zed for macOS](./docs/src/development/macos.md). The release bundle is made with `script/bundle-mac`, which needs `SHARPDBG_DIST` to point at a published SharpDbg build.

## Licensing

The source code is licensed like Zed's: primarily GPL-3.0-or-later, with Apache-2.0 components where marked. See the `LICENSE-*` files.
