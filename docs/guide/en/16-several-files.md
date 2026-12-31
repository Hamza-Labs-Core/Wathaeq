# Several files

Open several PDF files in one window. Each one has a tab under the title bar.

## Open another file

- Click **Open a file** in the toolbar or at the end of the tabs, or press <kbd>Ctrl+O</kbd>. You can choose several files at once.
- A file that is already open is shown, not opened a second time.
- A network drive can take a while to answer. A line above the page then says **Waiting for…**, and you can go on reading the other files. **Cancel** stops it. After about 10 seconds without an answer, Wathaeq gives up and says so. If you started a comparison, were typing a password or had a question to answer when it responds, the file gets a tab but does not show by itself.
- Once the drive answers, Wathaeq reads the file. Until a large file on a slow drive is read, the window does not react.

A PDF that you double-click in its folder opens in a window of its own.

## Go from file to file

- Click a tab. The row of tabs appears when two or more files are open. In Arabic the tabs start on the right.
- Press <kbd>Ctrl+Tab</kbd> for the next file and <kbd>Ctrl+Shift+Tab</kbd> for the one before.
- Press <kbd>Tab</kbd> until the row of tabs has the focus. Then <kbd>←</kbd> and <kbd>→</kbd> move along the tabs.
- Click **All open files** at the end of the tabs for a list.

Each file keeps its page, its zoom, its changes and its own **Undo**. A dot marks a file with unsaved changes.

A password, page lists or a signature that you did not apply yet also wait in their tab until you come back. They are not in the [recovery copies](10-save.md#if-wathaeq-stops-before-you-save).

## Close a file

Click the cross on its tab, or press <kbd>Ctrl+W</kbd>. If it has unsaved changes, Wathaeq asks first and names the file. Closing the window asks about each changed file in turn. See [Close the file](10-save.md#close-the-file).

## Open the same files next time

Click **All open files**, then turn on **Open these files next time**. When you start Wathaeq without a file, it opens them again. The list stays on this computer. Turn it off to remove the list.

With one file open there is no such button. Press <kbd>Ctrl+K</kbd> and run **Open these files next time, or stop**.

A window that opened for a PDF you double-clicked leaves the list alone, unless you turn this on there.

## Compare two files

See what changed between two versions of a file.

1. Open the new version.
2. Click **Compare with another file** in the toolbar, or press <kbd>Ctrl+K</kbd> and run it. In a narrow window only the command is there.
3. Choose the old version. If it has a password, type it in the bar.

The old file is on one side and the new one on the other. What was added is green, what was removed is red, and what is different is orange. A list beside them names each change with its page. The list is hidden when the window is narrow.

- Press <kbd>↓</kbd> and <kbd>↑</kbd>, or click **Next change** and **Previous change**, to go from one to the next. Both files move there.
- <kbd>PgDn</kbd> and <kbd>PgUp</kbd> move both files.
- **Swap old and new** turns it round.
- <kbd>Esc</kbd> closes the comparison. It does not change either file.
- Files that you drop on the comparison open as tabs, and the comparison closes.

Changes that you have not saved count too. To see them, compare the file with itself: the old side is what is saved.

Wathaeq compares the words, not the page they are on. A new page or a longer paragraph does not turn everything after it into a change.

- A page that is a scan or a picture is only called the same when both files have exactly the same picture. Otherwise the line at the top counts it as not compared, so look at it yourself. Two scans of one sheet are never exactly the same. A page number or a header typed on such a page is compared as text. Where a page number changed, the picture under its digits is not compared.
- Pages with drawings and no text are compared by their look.
- Pictures and drawings are compared too, also on a page where some words changed. Letters that changed or moved can hide what lies under them on a picture, or on a drawing that changed. That can't be compared, and a line at the top then says on how many pages something is uncertain. When the same words and the drawings are at other places, only the words are compared. A line at the top says on how many pages that is so. Very small changes in a picture can be missed.
- A very small difference is not marked, such as another font with nearly the same letters, or a thin pale line. A line at the top counts those pages together with the uncertain ones.
- Another color or font of the same words is a change when the words stay in the same places. When the lines are broken elsewhere, only the words, their colors and the pictures are compared.
- A page number at the top or bottom that is different is not listed. A line at the top of the window says that there are some. A number counts as a page number when it is close to the position of its page, stands after a word such as "Page", or is written like "3 of 9". All others are listed, such as the numbers of bills.
- Not compared: comments, the text of notes, the addresses that links go to, and what is in form fields but not shown.
- A sentence that moved is shown as removed in one place and added in the other.

What it says when there is nothing in the list:

- **No differences found.** The words, their places, and everything drawn on the pages are the same.
- **No visible differences found.** The same, but there are pages among them that are compared by their look.
- **Only page numbers are different.** Everything else is the same.
- **The words are the same.** The words were compared, but not the look of every page.
- **Not everything could be compared.** Some pages are scans, have small differences that are not marked, or have parts that are uncertain because letters that changed or moved lie over them. Or some text or pictures can't be read. Look at those pages yourself.

## Save beside another file

A file that is open in another tab is never written over. If you opened the edited copy of a file beside it, the next save makes another copy.
