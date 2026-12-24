# SPDX-License-Identifier: MPL-2.0
# A small window to drag files from, through the drag and drop of Windows (OLE).
#   source.ps1 <x> <y> <file>...
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$files = New-Object System.Collections.Specialized.StringCollection
$files.AddRange([string[]]$args[2..($args.Count - 1)])
$form = New-Object System.Windows.Forms.Form
$form.FormBorderStyle = 'None'
$form.StartPosition = 'Manual'
$form.TopMost = $true
$form.BackColor = [System.Drawing.Color]::Green
$form.SetBounds([int]$args[0], [int]$args[1], 100, 100)
$form.Add_Shown({ [Console]::Out.WriteLine('ready') })
$form.Add_MouseDown({
    $data = New-Object System.Windows.Forms.DataObject
    $data.SetFileDropList($files)
    [Console]::Out.WriteLine('started')
    # Returns when the files are let go.
    $done = $form.DoDragDrop($data, [System.Windows.Forms.DragDropEffects]'Copy, Move, Link')
    [Console]::Out.WriteLine("done: $done")
})
[System.Windows.Forms.Application]::Run($form)
