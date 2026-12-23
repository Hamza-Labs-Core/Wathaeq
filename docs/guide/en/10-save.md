# Save

Your changes are in the document, not in a file, until you save. The line above the grid says **Unsaved changes** until you do.

## Save the document

Press <kbd>Ctrl+S</kbd>, click **Save** in the title bar, or click **Save** at the end of the actions bar.

The status bar then says **Saved (incremental)** or **Saved (compact)**. The line above the grid says **All changes saved**.

## Where the file goes

Wathaeq never changes the file you opened. It writes a new file beside it, with `-edited` added to the name. For `report.pdf` it writes `report-edited.pdf`.

If a file with that name already exists from an earlier save, Wathaeq writes over that one.

If the PDF is in the Wathaeq program folder, the new file goes to your Documents folder instead. The status bar shows the path.

## Two ways to save

Click **Save mode: Incremental (switch to Compact)** to change the way the file is written.

- **Incremental** is the default. It keeps the original bytes of the file and adds your changes at the end. It is the safe choice for a signed PDF.
- **Compact** writes the whole file anew and leaves out what is no longer used.

## An encrypted file

For a file that opens with a password, Wathaeq saves in **Compact** mode.

The new file is encrypted like the original, unless you click **Confirm saving an unencrypted Compact copy**. Then anyone can read the new file without a password.

## What Wathaeq does not write over

- The file you opened.
- A file that you inserted or merged into the document. A new name gets `-2`, `-3`, and so on.

## Close the file

Wathaeq closes without a question, even with unsaved changes. Save before you click **Close**.
