# webtree

`/proc` for a browser tab.
webtree dumps the tab's accessibility tree to disk as plain files.
That tree is what the browser exposes to screen readers: every section, button, link and field.

![From a terminal, webtree types into a sign-in form in Chrome, clicks its button, opens a second tab and switches back](demo.gif)

The page in the demo becomes this folder:

    ~/web/
    ├── README             what the files mean
    ├── _text              visible text, in reading order
    ├── _title  _url       page title and address
    ├── primary_navigation/
    │   ├── home_link
    │   └── help_link
    └── main/
        ├── sign_in_heading
        └── login_form/
            ├── email_input
            └── sign_in_btn

- A directory is a section of the page. A file is one control, holding its role, name and value.
- Read with `ls`, `cat` and `grep`. Write with `webtree click <file>` and `webtree type <file> <text>`.
- It is a snapshot on disk, not a mounted filesystem.
- It uses the OS accessibility API: AX on macOS, AT-SPI on Linux, UI Automation on Windows. No browser extension and no debug port.

## Quick start

1. Install it.

       brew install zdk/tools/webtree

   On Linux or Windows, or without Homebrew, see [Other ways to install](#other-ways-to-install).

2. Open a page in Chrome.
3. Write it out to `~/web`.

       webtree chrome

   The first run on macOS opens System Settings. Turn on your terminal app there, then run the command again.

4. Look around.

       ls ~/web
       cat ~/web/_text
       cat ~/web/main/login_form/email_input

5. Type and click.

       webtree type ~/web/main/login_form/email_input ada@example.com
       webtree click ~/web/main/login_form/sign_in_btn

That is the whole flow. The rest is optional:
[Use cases](#use-cases) · [Good to know](#good-to-know) · [More commands](#more-commands) · [Other browsers](#other-browsers) · [Other ways to install](#other-ways-to-install) · [Limits](#limits)

## Use cases

The main one: let a terminal agent, such as Claude Code or pi, read the tab you are looking at.
The page can be behind a login, because webtree uses the browser you already have open.

[More use cases](docs/use-cases.md) covers agents, shell scripts and accessibility checks.

## Good to know

- The folder shows the page as it was when the command ran. `type` and `click` refresh it. Run `webtree` again when the page changes on its own.
- A refresh removes every file in the folder that is not on the page, so keep your own files elsewhere.
- To use another folder, run `export WEBTREE_DIR=/path/to/folder` first.

## More commands

    webtree open <address>       open an address in a new tab
    webtree tab                  list the tabs of every open browser
    webtree tab <number|title>   switch to a tab
    webtree help                 list every command and browser name

## Other browsers

For a browser that `webtree help` does not list, pass the id your OS uses for it.

    webtree com.google.Chrome.beta   macOS: the bundle identifier
    webtree librewolf                Linux: part of the app's name, while it is open
    webtree thorium.exe              Windows: the program file

## Other ways to install

1. Download the file for your OS from the [releases page](https://github.com/zdk/webtree/releases).
2. Unpack it and move `webtree` to a folder on your `PATH`.

       tar xzf webtree-*.tar.gz
       sudo mv webtree /usr/local/bin/

3. Set up your OS once.
   - macOS: if the system blocks the file, run `xattr -d com.apple.quarantine /usr/local/bin/webtree`.
   - Linux: install `at-spi2-core`. The first run turns on the desktop's accessibility setting, so restart Chrome once if it was open.
   - Windows: nothing to do.
4. Go back to step 2 of [Quick start](#quick-start).

If you have Rust, you can build from this folder instead: `cargo install --path .`

## Limits

- macOS: the screen must be unlocked.
- Linux: `webtree type` needs X11, not Wayland, and the browser window in front.
- Tested with Chrome on all three OSes, plus Firefox and Chromium on Linux.

## Test

`cargo test` runs the unit tests.
`test/e2e.sh` and `test/headless.sh` drive a real browser. Each one explains its use in its first lines.
