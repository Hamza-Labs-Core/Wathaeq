# Save

Your changes are in the document, not in a file, until you save. The line above the grid says **Unsaved changes** until you do.

## Save the document

Press <kbd>Ctrl+S</kbd>, click **Save** in the title bar, or click **Save** at the end of the actions bar.

The status bar then says **Saved (incremental)** or **Saved (compact)**, with the name of the file. The line above the grid says **All changes saved**.

## Where the file goes

For an original PDF, Wathaeq writes a new file beside it, with `-edited` added to the name. For `report.pdf` it writes `report-edited.pdf`.

If a file with that name is already there, Wathaeq keeps it and picks a free name: `report-edited-2.pdf`, then `report-edited-3.pdf`, and so on. While the window stays open, each new save updates the file that this window made.

If you reopen a copy on the same device, **Save** updates it in place when Wathaeq recognizes the path and the contents still match its last save. If another app changed it or the local record is gone, Wathaeq makes another copy.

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

Files attached to the document stay, and so do its title, author and other properties, layer names, scripts and hidden page templates. Some forms have a second copy of all field values (XFA). It stays as long as no page was deleted.

## An encrypted file

The passwords of an encrypted file don't go into the new file. To lock the new file too, [give it a password](19-file-password.md#save-with-a-password).

Otherwise **Save** shows an error, in English, until you agree to a copy without encryption:

1. In **Organize mode**, click **Confirm saving an unencrypted Compact copy**, near the end of the actions bar.
2. Click **Save**.

**Anyone can open the new file without a password.** The file you opened stays encrypted.

## What Wathaeq does not write over

- An original PDF or an unrecognized copy.
- A file that you inserted or merged into the document.
- A file that is open in another tab.
- A copy that another program changed since you saved it. In **Save As** you can choose to replace it.

## Close the file

With unsaved changes, Wathaeq asks **Save changes to “name.pdf” before closing?** with the name of your file.

- **Save** saves the document, then closes the window. If the save does not work, the window stays open and shows the reason.
- **Keep editing**, or <kbd>Esc</kbd>, keeps the window open.
- **Discard changes** closes the window without saving.

If Wathaeq can't read part of the file while it saves, the window or tab stays open once for each such file, so that you can read the line at the bottom. Close it again when you have read it.

When you close a tab with unsaved changes, the same question asks about its file. Only the tab closes. Wathaeq also asks when you typed a password, chose what others may do, wrote page lists or drew a signature in that tab, and did not apply it.

When you close a window with several files, the question comes for each changed file in turn. A file that you answered with **Discard changes** is closed at once. It stays closed if you choose **Keep editing** for a later file.

Saving leaves out files that still wait in the merge queue, and what you typed or drew and did not apply, such as a watermark, a password or a signature. A bar then says **Something you entered or chose is not in the document yet. Close anyway?** Click **Go back** to add them, or **Close anyway**.

The bar also asks when you marked places to black out and did not make the new file: **What you marked to black out is not blacked out yet. Close anyway?** The marks go when you close the file yourself. See [Black out for good](20-black-out.md).

While Wathaeq still writes files, such as a smaller copy or all attached files, Wathaeq asks before the window closes. **Keep waiting** leaves the window open, and you can close it when the files are done. **Stop and close** stops the writing. Files that are finished stay, and no half-written file is left behind. The parts of a split that is not finished are removed.

On a Mac, <kbd>Cmd+Q</kbd> asks the same question. So does **Quit** from the Dock.

When the computer shuts down or restarts, or when you sign out, Wathaeq asks about unsaved changes as it does when you close it, on Windows and on a Mac. An installer that closes open apps on Windows waits for the same question. A print job or a save that is still running holds up the shutdown too. Otherwise nothing is held up.

- On Windows, the shutdown screen says that Wathaeq has unsaved changes. Choose Cancel there to get to the question. If you choose “Shut down anyway” instead, Wathaeq closes without an answer and offers a copy of the changes in your document the next time.
- A Mac stops the shutdown. Answer the question, then shut down again.

On Linux there is no question at a shutdown. Wathaeq keeps a copy of your changes at once and offers it the next time you open Wathaeq.

## If Wathaeq stops before you save

A few seconds after a change, Wathaeq keeps a copy of the document with your changes on your computer. When you save, undo the changes or choose **Discard changes**, the copy is deleted.

If Wathaeq or the computer stops first, a bar asks the next time you open Wathaeq: **The last changes to “name.pdf” were not saved. There is a copy from 14:32. Get them back?** The time is when the copy was made.

- **Get them back** opens the document with your changes in a tab. Save it to keep them. The steps before that can't be undone any more.
- **Don't keep them** deletes the copies. The bar names the files first, and you confirm with **Delete them** or go **Back**.
- **Later**, or <kbd>Esc</kbd> while the bar has the keyboard, keeps them and asks again the next time.

Wathaeq also makes the copy at once when the computer shuts down or restarts, or when you sign out, in case you shut down without an answer to its question. The computer does not wait long, so with a very large file the last changes can be missing. On Linux it depends on the desktop: some close apps without telling them first, and then the last changes can be missing too. If Wathaeq stops in another way, the changes of the last few seconds can be missing, and so can words that you were still typing. The larger the file, the less often it is copied: one of 500 MB about every two minutes. The copy of a file with a password opens only with that password.

The copy holds the changes that are in the document, and the places that you marked to black out. The marks come back as marks: nothing is blacked out until you make the new file. The copy does not hold files that wait in the merge list, or a watermark that you typed but did not apply. If a question about a signed file or a form is still open, the words you typed are in the copy. Clearing the form and deleting a comment are not, until you agree.

If Wathaeq can't keep a copy, for example because the disk is full, it tries again. If that fails too, a line says so. Save the file then.

A copy that can't be read, such as one from another version of Wathaeq, is offered once. It is not deleted.

## Flatten comments and forms

Press <kbd>Ctrl+K</kbd> and choose **Flatten comments and forms**. Read the warning, then press <kbd>Enter</kbd> on **Make a Flattened Copy**. Wathaeq saves a new file such as **report-flattened.pdf** beside the original, adding a number if needed.

Visible comments, signature pictures and field answers become part of the page. You lose pop-up text, replies, editable fields and digital signature validity in the copy. Keep the original for later edits and signature verification. Flattening does not redact information or prevent someone from editing the PDF with other tools. If a drawing is missing, Wathaeq may refuse to make the copy.

## Remove Hidden Information

Open **Organize** and choose **Remove Hidden Information…**. You can also find it in the command palette. Wathaeq inspects your current edits and lists only the categories it finds.

Use <kbd>Tab</kbd> to move between choices and <kbd>Space</kbd> to toggle them. Clear a box to keep that category. Removing forms also removes their values. Removing comments can change what appears on the page. Removing hidden layers keeps the visible drawing and removes the layer controls. Removing reading structure can affect screen readers.

Choose **Save New Copy…** and enter an unused filename. Even with every box cleared, the new file drops old revisions and unreachable objects. Digital signatures will no longer be valid. Your open file stays unchanged.

Check the new file before sharing. To remove visible words or pictures, use **Black Out**.

When **Save As** points to a symbolic link, Wathaeq updates its target and keeps the link. Choose another name if the target is missing or in use.

## Check or save PDF/A

Press <kbd>Ctrl+K</kbd> and choose **Check or save PDF/A**. Wathaeq checks and converts files itself, and nothing else has to be installed. The PDF stays on this computer.

The built-in check looks at the file structure, the metadata, colors, fonts, pictures, transparency, actions, layers and attached files. For fonts and color profiles it checks that their parts and tables are there and well formed. It does not work through every number inside a color profile. It also does not compare the widths of letters with those in the font, read the outlines of the letters, look inside JPEG 2000 pictures, or check added kinds of metadata. When it meets something that it can't read or look up, the check is incomplete. For a check of every rule, install Java and the veraPDF 1.30.4 command-line validator. Set the environment variable `WATHAEQ_VERAPDF_JAR` to the full path of the trusted CLI JAR, then restart Wathaeq. Both checks are used then, and a file passes only if it passes both. The result says which check it comes from. If veraPDF is set up but can't start, the check is incomplete and no archival copy is saved. Remove the variable to use only the built-in check.

Choose **Check original PDF/A** to check the file as opened, before edits. The supported profiles are PDF/A-1b, 2b, 2u, 3b and 3u. A failed check lists the affected entries or rule numbers. An incomplete check means conformance is unknown.

Choose **Save PDF/A-2b copy** to archive the current pages and edits in a new file. The copy has no encryption or valid digital signatures. If authorized, confirm saving an unencrypted Compact copy first. Keep the original if you need its signature, forms or attachments.

Wathaeq tries to keep the page text and artwork. If the resources cannot pass validation, it may use fixed page images with a searchable layer for text it can read. Check the appearance and search results. Wathaeq saves the archive only after the entire copy passes validation.
