# Use cases

webtree reaches a page that is already open and logged in, from a shell.
Nothing is installed in the browser.

## The main one: let an agent read your tab

A page that needs a login is open, such as a failed deploy, a ticket or a dashboard.
In a terminal agent such as Claude Code or pi, you type:

> Read the tab I have open and tell me why the deploy failed.

The agent runs two commands and has the page as text.

    webtree chrome
    cat ~/web/_text

It can then act with `webtree click`, for example to press Retry.

Tell the agent about webtree once.
For Claude Code, install the skill. It tells the agent when to reach for webtree.

    mkdir -p ~/.claude/skills/webtree
    curl -fsSL https://raw.githubusercontent.com/zdk/webtree/main/skills/webtree/SKILL.md \
      -o ~/.claude/skills/webtree/SKILL.md

For any other agent, one line in its instruction file is enough:

    To read or click in my browser tab, run `webtree chrome`, then read ~/web/README.

## More with an agent

- **Fix from an error page.** A CI log or a cloud console error is open. "Read my tab and find the cause in this repo."
- **Build from a ticket.** A Jira, Linear or Confluence page is open. "Implement what this ticket asks."
- **Follow docs behind a login.** A vendor support page is open. "Do the steps on this page."
- **Fill a form from local data.** "Fill this form with the values in `config.yaml`." The agent types each field. You press Submit.
- **Smoke-test your own app.** "Open `http://localhost:3000`, submit an empty email, and check that an error shows."
- **Work across tabs.** "Which of my open tabs is the AWS bill?" The agent lists the tabs with `webtree tab` and switches to the right one.

## With a plain script

Wait for a page, then tell me.
This suits pages that update on their own, because webtree does not reload them.

    until webtree chrome >/dev/null && grep -q Passed ~/web/_text; do sleep 60; done
    echo "build passed"

Pull data out of a site that has no export button.
`webtree tab` switches to the tab with that word in its title and writes it out.

    webtree tab invoices
    grep -i total ~/web/_text > totals.txt

Feed a page to another tool.
On macOS, this puts the page text on the clipboard.

    webtree chrome && pbcopy < ~/web/_text

## For developers

Check accessibility.
The folder is what a screen reader gets from the page, so `diff` shows what a change did to it.

    webtree chrome && cp -r ~/web /tmp/before
    # change your code and reload the page
    webtree chrome && diff -r -x .webtree /tmp/before ~/web

Attach the folder to a bug report.
It is a text record of what the page showed. Check it for private data first.

    tar czf page.tar.gz -C ~ web

## When not to use it

- **The page is public.** A plain fetch such as `curl` is simpler.
- **You need to see the page.** Charts, images and canvas apps do not appear in the files.
- **The list loads as you scroll.** Only the rows already on the page are in the folder.
- **There is no desktop.** webtree needs a browser open in a desktop session, so it does not fit a server.
- **An agent works alone on a sensitive site.** webtree has no permission prompts of its own.
