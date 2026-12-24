# Read a PDF

Read in **Reader mode**.

## Move from page to page

- Scroll with the mouse wheel.
- Click **Next page** or **Previous page**, or press <kbd>Page Down</kbd> and <kbd>Page Up</kbd>.
- Press <kbd>Home</kbd> for the first page and <kbd>End</kbd> for the last.
- Click a thumbnail in the side pane under **Page thumbnails**.
- Click a title under **Outline** to go to its page. Click **Collapse** or **Expand** to hide or show the titles under it.

Click **Sidebar** to show or hide the side pane.

### Go to a page

1. Click the page number in the toolbar, or press <kbd>Ctrl+G</kbd>.
2. Type the number and press <kbd>Enter</kbd>. <kbd>Esc</kbd> leaves you where you are.

If the pages have labels, such as iv or A-2, the toolbar shows the label with the number after it. Type either one. When a label and a number are the same, the label counts.

### Back to where you were

After a link, a search, a title or a page number, press <kbd>Alt+←</kbd> to go back to the place you came from, and <kbd>Alt+→</kbd> to go forward again. The command field has them as **Back to where you were** and **Forward again**. All the results of one search count as one step. When pages are moved, it still goes back to the same page. Each open file has its own way back.

## Change the outline

The outline is the list of titles beside the pages. Other readers show it as bookmarks. The tools above the list change it:

- **Add a title** adds one for the place you are reading, and you type its name. If you selected text, that text is the name. The command field has **Add a title** too.
- **Rename the title**, or double-click the title, or press <kbd>F2</kbd>. <kbd>Enter</kbd> keeps the new name and <kbd>Esc</kbd> the old one.
- **Move the title up** and **Move the title down** change the order.
- **Put it under the title above** and **Take it out one level** change the level.
- **Delete the title**, or press <kbd>Delete</kbd>. The titles under it are deleted with it.

The tools work on the title you clicked. A title moves together with those under it. <kbd>↑</kbd> and <kbd>↓</kbd> go through the titles. Press <kbd>Ctrl+Z</kbd> to undo. The change is in the file when you save.

When you delete a page, the titles that lead to it go too. If the author of a file with a password does not allow changes, its titles stay as they are.

## Zoom

- Click **Zoom in** or **Zoom out**. Each step makes the page 20% larger, or takes one such step back. The zoom goes from 25% to 800%.
- Click the percentage to fit the page to the width of the window. The same is **Fit width** with <kbd>Ctrl+0</kbd>.
- When the page is wider than the window, a slider under the page moves it left and right.

## Rotate and page view

- Click **Rotate view** to turn all pages 90° clockwise. Press <kbd>Ctrl+Shift+R</kbd> to turn them the other way. The file does not change.

### Page layout

Click **Page layout** to choose how pages are shown:

- **Fit width** or **Fit whole page**, also with <kbd>Ctrl+0</kbd> and <kbd>Ctrl+9</kbd>.
- **One page at a time**, instead of all pages in a row.
- **Two pages side by side**, also with <kbd>Ctrl+2</kbd>.
- **First page alone**, for a book with a cover.
- **Start on the right**, for a book that opens from the right. Wathaeq turns this on by itself for Arabic documents.

## Copy text

1. Drag over the text to select it. You can drag on into the next pages: turn the mouse wheel while you hold the button, or move the pointer above or below the pages. The further out it is, the faster they scroll.
2. Press <kbd>Ctrl+C</kbd> or click **Copy**. The text goes to the clipboard as plain text.

Check the text after you paste it. Some Arabic words can come out with their letters in the wrong order, an amount such as "250 USD" can come out as "USD 250", and on a page with columns the lines of the columns can be mixed. When a file does not say which letters it shows, Wathaeq tells you that some text could not be read.

Or click where it begins, scroll to the end and click there while you hold <kbd>Shift</kbd>. With one page at a time, a drag stays on the pages that are shown.

Press <kbd>Ctrl+A</kbd> to select all the text of the page. Press it again to select the text of every page. A long document can take a while to copy, and you can keep reading.

## Follow a link

1. Click a link on the page.
2. A bar shows the address: **Open external link: …**. Some links are marked **Unsafe link**. Check the address before you open the link.
3. Click **Open** to open it in your browser or mail program. Click **Cancel** or press <kbd>Esc</kbd> to stay in Wathaeq.

With the keyboard, press <kbd>Tab</kbd> until the link on the page has a frame, then press <kbd>Enter</kbd>. <kbd>Tab</kbd> goes to the links in view first, and then into the fields of a form.

A link to another page of the PDF jumps to that page. Other links, such as ones that start a program, do nothing.

## Read with a screen reader

A screen reader finds each page by its number, and after it the text of the page line by line. Links have a name with their words and the site they lead to.

- Only the pages in view are read. Go to the next page with <kbd>Page Down</kbd>.
- The page says when its text is still being read, when it has no text, and when some of its text could not be read. A scanned page has no text.
- The text you type in form fields and the text comments are not repeated in the lines of the page. The fields have names of their own, and the comments are in the side pane.
- Some files do not say which letters they show, and Wathaeq then guesses some of them. The page says that some of its text may be wrong, but in rare files letters can be wrong without a message.
- Headings are read as ordinary lines.

This was checked on Windows with NVDA. Other screen readers have not been tried.

## What the shield tells you

The shield in the toolbar shows what Wathaeq found in the file. Click it for the details under **Document Protection**.

- **Protected · No scripts.** Wathaeq found no scripts, no signatures and no weak encryption.
- **N active items blocked.** The file holds scripts or actions. Wathaeq does not run them.
- **Unverified signatures (N).** The file is signed, and Wathaeq has not verified the signatures. This does not mean that they are false. See **Signatures** in the side pane.
- **Legacy weak encryption.** The file uses old, weak encryption.
- **Scan incomplete.** The file was too large or too complex to check in full.

Wathaeq never runs the scripts of a PDF.

## Attached files and signatures

- **Attached files** lists the files inside the PDF. A warning marks one that may be unsafe. You can save them, as described below.
- **Signatures** lists the signatures of the file and whether each one was verified.

## Save an attached file

1. Press <kbd>Ctrl+K</kbd> and run **Attached files**.
2. Click the save button next to the file. Or click **Save All Files** to save all of them in one folder.
3. Choose where to save.

Wathaeq only saves these files. It never opens or runs them.

- **Files that can run something.** Before it saves a program, a script, an installer, a shortcut, a disk image, a web page, a file that changes system settings, or an Office file with macros, Wathaeq says what the file is and asks you. It asks too when the name hides its real ending, and when the content is not what the ending says, such as a `report.pdf` that is not really a PDF. To answer with the keyboard, use <kbd>Tab</kbd> and <kbd>Enter</kbd>.
- **The mark of the system.** On Windows and Mac, a saved file is marked as one that came from elsewhere, so the system can warn you before it opens it. Some drives, such as USB sticks, cannot keep the mark. Wathaeq then tells you.
- **All files at once.** Together they can take up to 1 GB. If they are larger, Wathaeq says so and saves nothing, and you can save them one by one. **Stop** ends the work. The files already saved stay.
- **Files that are not listed.** If a PDF has very many attached files, a line above the list says that there are more. A file marked **Not inside this PDF** is only named there, so Wathaeq cannot save it.
- **Names.** Characters that a file name cannot have are replaced, and those that hide the real ending are left out. When you save all files, none of them replaces a file that exists: `list.csv` becomes `list-2.csv`.
