# Fix problems

## Update Wathaeq

Wathaeq looks for a new version by itself. You can also check at any time.

1. Press <kbd>Ctrl+K</kbd> and run **Check for updates**. You can also click **About Wathaeq** and then **Check for updates**.
2. When a new version is ready, a bar under the title bar says **Version x.y.z is available.** Click **Update now**.
3. Nothing is installed until you choose it. Each update is checked against the publisher's signature before it runs.

- All Wathaeq windows close for the update. A window with unsaved changes first asks whether to save them, and names the file. If several files in a window have changes, it asks about each one in turn. Choose **Save**, **Cancel update** or **Discard changes**. If you cancel in any window, every window stays open and nothing is installed.
- The update also stops once for each file that Wathaeq can't fully read while it saves. Read the line at the bottom of that window, then start the update again.
- While Wathaeq waits for another window, you can also click **Cancel update** in the bar.
- While a check runs, click **Cancel update check** to stop it.
- While the update installs, you cannot edit. When it is done, your documents open again on the page where you were. A window with several files brings back all its tabs. If you saved during the update, the saved copy opens.
- A document with a password asks for it again. If a file was moved or deleted, Wathaeq names it and opens the others.
- To close the bar, click **Dismiss update notice**.

## Remove Wathaeq

- On Windows, open **Settings**, then **Apps**, then **Installed apps**. Choose Wathaeq and uninstall it. Your PDF files stay where they are.
- What Wathaeq keeps for you also stays: the lists of recent files and of files to open again, the signature you kept, [copies of changes you did not save](10-save.md#if-wathaeq-stops-before-you-save) and the logs. To delete them too, tick **Delete my data** in the window that opens when you uninstall. It is off at first. It deletes the whole folder `%LOCALAPPDATA%\Wathaeq` and everything in it, and you cannot undo that. The language, the theme and the dark page stay, because they belong to all Maktab apps that use the shared Settings.
- Personal files that you keep inside the program folder are kept when you update or remove Wathaeq. It is still better to keep them in another folder.

## A file does not open

- A message box says why, for example **Failed to open PDF**. Check that the file is a PDF, that it is not damaged, and that you may read it.
- **The password does not work.** The box says **Incorrect password. Please try again.** Ask for the password.
- **Only part of the file is shown.** The line **Safety limit reached** means the file is too large or too complex. You cannot change or save it.

## A page is not drawn in full

- **Part of a page in view couldn't be shown** means the page is too complex to draw in full. Your file is not changed.
- **Page N is incomplete** on a thumbnail marks the same page.
- **Failed to render a page.** Wathaeq could not draw that page. Open the file in another PDF reader to read it.

## Save does not work

- The reason appears in a line above the page, in English.
- An encrypted file can only be saved without its encryption. See [An encrypted file](10-save.md#an-encrypted-file).
- A document that is shown only in part cannot be saved.
- A file inside the Wathaeq program folder is saved to your Documents folder instead. The status bar shows the path.
- Wathaeq never writes over the file you opened, or a file you inserted. Look for the new name beside the file, or choose one with [Save As](10-save.md#choose-the-name-and-the-folder).

See [Save](10-save.md).

## A signature box can't be signed

- **Save your changes, then open the saved file to check or sign it.** The file has changes since you opened it. Save it and open the new file.
- **This file keeps the box in a compressed part, where it can't be signed here.** Ask the author for a copy that was saved without that compression.
- **Cannot sign.** The certificate is out of date, is not meant for signing, or does not match the key.
- A box with a lock can't be signed. Its author, or an earlier signature, locked it.

## A link does not open

Only web and mail addresses open, and only after you click **Open**. Other links do nothing. Check the address in the bar before you open it.
