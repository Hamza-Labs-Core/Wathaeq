# Save

Your changes are in the document, not in a file, until you save. The line above the grid says **Unsaved changes** until you do.

## Save the document

Press <kbd>Ctrl+S</kbd>, click **Save** in the title bar, or click **Save** at the end of the actions bar.

The status bar then says **Saved (incremental)** or **Saved (compact)**, with the name of the file. The line above the grid says **All changes saved**.

## Where the file goes

Wathaeq never changes the file you opened. It writes a new file beside it, with `-edited` added to the name. For `report.pdf` it writes `report-edited.pdf`.

If a file with that name is already there, Wathaeq keeps it and picks a free name: `report-edited-2.pdf`, then `report-edited-3.pdf`, and so on. While the window stays open, each new save updates the file that this window made.

If the PDF is in the Wathaeq program folder, the new file goes to your Documents folder instead. The status bar shows the path.

## Choose the name and the folder

1. Press <kbd>Ctrl+Shift+S</kbd>, or click **Save As** in the toolbar. In a narrow window, press <kbd>Ctrl+K</kbd> and run **Save As**.
2. Choose a folder, type a name and confirm. If a file with that name is already there, your system asks before it is replaced.

From then on the tab shows the new file, and **Save** updates it. The file you opened stays as it was.

If another program changed the new file in the meantime, **Save** leaves it alone and writes a new one, with `-edited` added to the name. The tab then shows that name.

If the network drive of a file does not answer, a line in the status bar says that saving waits for it. You can go on working meanwhile, and changes that you make until the drive answers may be saved too. If another file is showing when the drive answers, nothing is saved, and a line tells you so. The window stays open while a save waits, and an update waits too. If the drive has still not answered after about 10 seconds, nothing is saved either. Your changes stay in the window, and **Save As** can bring them to another place. Files on other drives are saved as usual.

If the file cannot be written, a line says why, for example that you cannot write in this folder. Nothing is saved then, and your changes stay in the window.

## Two ways to save

Click **Compact save** in the actions bar to change the way the file is written. When the button is on, files are saved as **Compact**; otherwise as **Incremental**.

- **Incremental** is the default. It keeps the original content of the file and adds your changes at the end. Use it for a signed PDF. Another reader can still report that the file changed after it was signed.
- **Compact** writes the whole file anew and leaves out what is no longer used. The signatures of a signed PDF are no longer valid in the new file.

**Incremental never removes the content of a page you delete.** The page is no longer shown, but its text and pictures stay in the file, and other programs can bring them back.

**Compact** takes a deleted page out of the file, with the pictures, form fields and comments that only this page used. If the content is private, use **Compact**. If Wathaeq can't read part of the file, it leaves nothing out there, and the line at the bottom says that content from deleted pages may still be in the file.

A **Compact** save keeps what belongs to the whole document, even when it says something about a deleted page:

- attached files
- the title, the author and other details about the document
- the names of layers
- scripts of the document
- the second copy of all field values that some forms have (XFA), as long as you delete no page

## An encrypted file

The passwords of an encrypted file don't go into the new file. To lock the new file too, [give it a password](19-file-password.md#save-with-a-password).

Otherwise **Save** shows an error, in English, until you agree to a copy without encryption:

1. In **Organize mode**, click **Confirm saving an unencrypted Compact copy**, near the end of the actions bar.
2. Click **Save**.

**Anyone can open the new file without a password.** The file you opened stays encrypted.

## What Wathaeq does not write over

- The file you opened.
- A file that you inserted or merged into the document.
- A file that is open in another tab.
- An edited copy from an earlier day, or one that another program changed since you saved it. In **Save As** you can choose to replace it.

## Close the file

With unsaved changes, a bar asks **Save your changes to “name.pdf” before closing?** with the name of your file.

- **Save** saves the document, then closes the window. If the save does not work, the window stays open and shows the reason.
- **Don't save** closes the window without your changes.
- **Cancel**, or <kbd>Esc</kbd>, keeps the window open.

On a Mac, <kbd>Cmd+Q</kbd> asks the same question. Quitting from the Dock, or shutting down the Mac, does not ask: save first.

## If Wathaeq stops before you save

A few seconds after a change, Wathaeq keeps a copy of the document with your changes on your computer. When you save, undo the changes or choose **Don't save**, the copy is deleted.

If Wathaeq or the computer stops first, a bar asks the next time you open Wathaeq: **The last changes to “name.pdf” were not saved. There is a copy from 14:32. Get them back?** The time is when the copy was made.

- **Get them back** opens the document with your changes in a tab. Save it to keep them. The steps before that can't be undone any more.
- **Don't keep them** deletes the copies. The bar names the files first, and you confirm with **Delete them** or go **Back**.
- **Later**, or <kbd>Esc</kbd> while the bar has the keyboard, keeps them and asks again the next time.

The changes of the last few seconds can be missing, and so can words that you were still typing. The larger the file, the less often it is copied: one of 500 MB about every two minutes. The copy of a file with a password opens only with that password.

If Wathaeq can't keep a copy, for example because the disk is full, it tries again. If that fails too, a line says so. Save the file then.

A copy that can't be read, such as one from another version of Wathaeq, is offered once. It is not deleted.
