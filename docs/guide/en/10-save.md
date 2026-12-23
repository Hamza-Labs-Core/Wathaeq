# Save

Your changes are in the document, not in a file, until you save. The line above the grid says **Unsaved changes** until you do.

## Save the document

Press <kbd>Ctrl+S</kbd>, click **Save** in the title bar, or click **Save** at the end of the actions bar.

The status bar then says **Saved (incremental)** or **Saved (compact)**, with the name of the file. You do not choose a name or a folder. The line above the grid says **All changes saved**.

## Where the file goes

Wathaeq never changes the file you opened. It writes a new file beside it, with `-edited` added to the name. For `report.pdf` it writes `report-edited.pdf`.

If a file with that name is already there, Wathaeq keeps it and picks a free name: `report-edited-2.pdf`, then `report-edited-3.pdf`, and so on. While the window stays open, each new save updates the file that this window made.

If the PDF is in the Wathaeq program folder, the new file goes to your Documents folder instead. The status bar shows the path.

## Two ways to save

Click **Compact save** in the actions bar to change the way the file is written. When the button is on, files are saved as **Compact**; otherwise as **Incremental**.

- **Incremental** is the default. It keeps the original content of the file and adds your changes at the end. Use it for a signed PDF. Another reader can still report that the file changed after it was signed.
- **Compact** writes the whole file anew and leaves out what is no longer used. The signatures of a signed PDF are no longer valid in the new file.

In **Incremental** mode, a page you delete is no longer shown, but its content can stay in the file. If the content is private, use **Compact**.

## An encrypted file

Wathaeq cannot save an encrypted file as an encrypted file. **Save** shows an error, in English, until you agree to a copy without encryption:

1. In **Organize mode**, click **Confirm saving an unencrypted Compact copy**, near the end of the actions bar.
2. Click **Save**.

**Anyone can open the new file without a password.** The file you opened stays encrypted.

## What Wathaeq does not write over

- The file you opened.
- A file that you inserted or merged into the document.
- An edited copy from an earlier day, or one that another program changed since you saved it.

## Close the file

With unsaved changes, a bar asks **Save your changes to “name.pdf” before closing?** with the name of your file.

- **Save** saves the document, then closes the window. If the save does not work, the window stays open and shows the reason.
- **Don't save** closes the window without your changes.
- **Cancel**, or <kbd>Esc</kbd>, keeps the window open.

On a Mac, <kbd>Cmd+Q</kbd> asks the same question. Quitting from the Dock, or shutting down the Mac, does not ask: save first.
