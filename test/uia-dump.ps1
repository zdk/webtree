# Print what Windows reports for every Chromium window: control type, class and name.
# Use it when webtree reads a page wrongly on Windows. Run it in Windows PowerShell, not pwsh.
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
$script:left = 500

function Dump($element, $depth) {
    if ($depth -gt 18 -or $script:left -le 0) { return }
    $script:left--
    $now = $element.Current
    $name = "$($now.Name)"
    if ($name.Length -gt 60) { $name = $name.Substring(0, 60) }
    "{0}{1} [{2}] '{3}'" -f ('  ' * $depth), $now.ControlType.ProgrammaticName, $now.ClassName, $name
    $kid = $walker.GetFirstChild($element)
    while ($kid) {
        Dump $kid ($depth + 1)
        $kid = $walker.GetNextSibling($kid)
    }
}

$top = $walker.GetFirstChild([System.Windows.Automation.AutomationElement]::RootElement)
while ($top) {
    if ($top.Current.ClassName -like 'Chrome_WidgetWin*') { Dump $top 0 }
    $top = $walker.GetNextSibling($top)
}
