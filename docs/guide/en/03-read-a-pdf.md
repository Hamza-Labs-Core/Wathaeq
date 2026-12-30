# Read a PDF

Read in **Reader mode**.

## Read in one column

Open **Page layout** and choose **Read in one column**, or press <kbd>Ctrl+K</kbd> and find the same command. Text wraps to the width of the window. Arabic paragraphs start on the right and English paragraphs on the left, whatever language the menus use.

Use <kbd>+</kbd> and <kbd>−</kbd> to change the text size. Scroll with <kbd>↑</kbd> and <kbd>↓</kbd>. Press <kbd>Page Down</kbd> or <kbd>Page Up</kbd> to turn one page at a time. Press <kbd>Esc</kbd> to return to the original layout on the same page.

This view follows the text the PDF supplies. Pictures and table layouts stay in the original view. If the page has no extractable text, try [recognizing scanned text](04-find-in-the-document.md).

## Present in full screen

In Reader mode, press <kbd>F5</kbd> or <kbd>Ctrl+L</kbd>, or choose **Full screen presentation** in the command field. The current page fills the available space without toolbars or sidebars. A screen reader announces the page number and total as you move.

- Click, or press <kbd>Space</kbd>, <kbd>Page Down</kbd> or <kbd>↓</kbd> for the next page.
- Right-click, or press <kbd>Shift+Space</kbd>, <kbd>Page Up</kbd> or <kbd>↑</kbd> for the previous page.
- In a right-to-left book, <kbd>←</kbd> goes forward and <kbd>→</kbd> goes back. In a left-to-right book the arrows work the other way round. The book sets the direction even when the menus are in another language.
- Press <kbd>Home</kbd> or <kbd>End</kbd> for the first or last page.
- Press <kbd>B</kbd> or <kbd>.</kbd> to black out the screen. Press again to show the page.
- Press <kbd>Esc</kbd> at any time to return to the reader with your previous layout and zoom.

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

### Zoom to a detail

Open **Page layout** and choose **Zoom to area**. Drag a box around the detail in either direction. The viewer fits the box to the window, up to 800%. To use the keyboard, press <kbd>Ctrl+K</kbd>, run **Zoom to area**, move the box with the arrow keys and resize it with <kbd>Shift</kbd> and the arrow keys. Press <kbd>Enter</kbd> to zoom or <kbd>Esc</kbd> to cancel.

Choose **Magnifier** from the same menu or command field. Move the pointer over small print or use the arrow keys. Hold <kbd>Shift</kbd> for finer steps. The lens doubles the size of the detail and keeps the page colors, including the dark page setting. Press <kbd>Esc</kbd> to put it away. The page zoom stays as it was.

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

When you copy across pages, the count includes only pages that supplied text. A message tells you if some text could not be read.

## Follow a link

1. Click a link on the page.
2. A bar shows the address: **Open external link: …**. Some links are marked **Unsafe link**. Check the address before you open the link. For a long address, choose **Show all** and scroll to check the end.
3. Click **Open** to open it in your browser or mail program. Click **Cancel** or press <kbd>Esc</kbd> to stay in Wathaeq.

With the keyboard, press <kbd>Tab</kbd> until the link on the page has a frame, then press <kbd>Enter</kbd>. <kbd>Tab</kbd> goes to the links in view first, and then into the fields of a form.

A link to another page of the PDF jumps to that page. Other links, such as ones that start a program, do nothing.

## Add, change or remove a link

1. Select words on one page. Press <kbd>Ctrl+K</kbd> and choose **Edit links**.
2. Type a full web address (HTTPS or HTTP), a mail address starting with `mailto:`, or a page number. A page link follows the page if you move it.
3. Leave the area blank for selected words. For a picture or another area, drag a rectangle on the page while the panel is open. You can also type four numbers separated by spaces. For example, `40 60 120 20` starts 40 points from the left and 60 from the top and covers 120 by 20 points.
4. Press <kbd>Enter</kbd> or choose **Add link**, then [save](10-save.md). The words and pictures look the same.

To edit a link, open **Edit links** on its page. Click the link or use <kbd>Tab</kbd> to reach **Next link** and press <kbd>Space</kbd> to go through the links. Replace the address or page number and choose **Change link**, or choose **Remove link** to keep just the words or picture. <kbd>Esc</kbd> closes the panel without applying the draft. <kbd>Ctrl+Z</kbd> undoes a change.

## Read aloud

Press <kbd>F8</kbd> or choose **Read aloud** from the command field (<kbd>Ctrl+K</kbd>). Wathaeq reads the selected text, or the current page if nothing is selected. Scans need a text layer.

Press <kbd>F8</kbd> again to pause or continue, and <kbd>Shift+F8</kbd> to stop. **Previous** and **Next** move between short passages. **Slower** and **Faster** change the speed. Continuing or changing speed starts the current passage again.

Speech stays on this computer. Wathaeq uses installed Windows desktop speech voices, **say** on macOS, or **espeak-ng** on Linux. It chooses Arabic or English by the letters on each line. If an Arabic voice is missing, install one for that speech engine and start again.

## Read with a screen reader

A screen reader finds each page by its number, and after it the text of the page line by line. Links have a name with their words and the site they lead to.

- Only the pages in view are read. Go to the next page with <kbd>Page Down</kbd>.
- The page says when its text is still being read, when it has no text, and when some of its text could not be read. A scanned page has no text.
- The text you type in form fields and the text comments are not repeated in the lines of the page. The fields have names of their own, and the comments are in the side pane.
- Some files do not say which letters they show, and Wathaeq then guesses some of them. The page says that some of its text may be wrong, but in rare files letters can be wrong without a message.
- Wathaeq estimates the language of each line from its letters. A line with both Arabic and English gets one language. Voice switching depends on your screen reader and installed voices.
- Headings are read as ordinary lines.

This was checked on Windows with NVDA. Other screen readers have not been tried.

## What the shield tells you

The shield in the toolbar shows what Wathaeq found in the file. Click it for the details under **Document Protection**.

- **Protected · No scripts.** Wathaeq found no scripts, no signatures and no weak encryption.
- **N active items blocked.** The file holds scripts or actions. Wathaeq does not run them.
- **Valid signatures (N).** The file is signed, and everything about the signatures was confirmed.
- **Unverified signatures (N).** The file is signed, and not everything about the signatures could be confirmed. This does not mean that they are false. [See whether a signature holds](15-sign-with-a-picture.md#see-whether-a-signature-holds) says why.
- **Signatures that are not valid (N).** The file was changed after signing, or a signature does not hold.
- **Legacy weak encryption.** The file uses old, weak encryption.
- **Scan incomplete.** The file was too large or too complex to check in full.

Wathaeq never runs the scripts of a PDF.

## Show and hide layers

Press <kbd>Ctrl+K</kbd> and choose **Layers**, or open **Layers** in the sidebar. On a floor plan, for example, you can hide the wiring to see the walls. Use <kbd>Tab</kbd> to reach a layer and <kbd>Space</kbd> to show or hide it. A locked layer stays as the author set it.

The page and thumbnails change immediately. These choices last only in this tab. Printing, text export and image export use the PDF’s own settings for each purpose. Hiding a layer does not remove its contents or protect private information.

## Attached files and signatures

- **Attached files** lists the files inside the PDF. A warning marks one that may be unsafe. You can save them, as described below.
- **Signatures** lists the signatures of the file and the result of checking each one. Click one for its details.

## Add or remove a file

1. Go to the page where you want a comment. Press <kbd>Ctrl+K</kbd> and choose **Attached files**.
2. Choose **Attach to document** for the whole PDF or **Attach as comment here** for this page. Choose a file from your computer. A comment appears near the top of the page. You can edit its text in **Comments**.
3. To remove either kind, choose **Remove** beside its name. Use <kbd>Tab</kbd> and <kbd>Enter</kbd> to operate the buttons. **Undo** reverses the change.
4. Save the PDF. An incremental save keeps earlier versions, including removed files. Use a compact save to discard earlier versions. A file used by another comment or entry remains in the PDF.

Programs and scripts can run commands when opened. If a warning appears, cancel unless you trust the source. Wathaeq never launches an attachment.

## Save an attached file

The list also includes files attached to a page as comments, often marked with a paperclip. Each shows its page number, name, size and any description. Choose **Go to page** to see the page. Use <kbd>Tab</kbd> to reach the page or save button and <kbd>Enter</kbd> to activate it. The same warnings apply to both kinds of attachment.

1. Press <kbd>Ctrl+K</kbd> and run **Attached files**.
2. Click the save button next to the file. Or click **Save All Files** to save all of them in one folder.
3. Choose where to save.

Wathaeq only saves these files. It never opens or runs them.

- **Files that can run something.** Before it saves a program, a script, an installer, a shortcut, a disk image, a web page, a file that changes system settings, or an Office file with macros, Wathaeq says what the file is and asks you. It asks too when the name hides its real ending, and when the content is not what the ending says, such as a `report.pdf` that is not really a PDF. To answer with the keyboard, use <kbd>Tab</kbd> and <kbd>Enter</kbd>.
- **The mark of the system.** On Windows and Mac, a saved file is marked as one that came from elsewhere, so the system can warn you before it opens it. Some drives, such as USB sticks, cannot keep the mark. Wathaeq then tells you.
- **All files at once.** Together they can take up to 1 GB. If they are larger, Wathaeq says so and saves nothing, and you can save them one by one. **Stop** ends the work. The files already saved stay.
- **Files that are not listed.** If a PDF has very many attached files, a line above the list says that there are more. A file marked **Not inside this PDF** is only named there, so Wathaeq cannot save it.
- **Names.** Characters that a file name cannot have are replaced, and those that hide the real ending are left out. When you save all files, none of them replaces a file that exists: `list.csv` becomes `list-2.csv`.

## Print

1. Press <kbd>Ctrl+P</kbd>, click **Print**, or run **Print or save as PDF…** from the command field.
2. Look at the pages. They are the pages that will come out, with the changes you made.
3. Choose the printer, copies, pages, paper, scale, sides and color. **Pages per side** puts 2, 4, 6, 9 or 16 pages on one side of the paper. You can also print a booklet. An Arabic document is bound on the right. Wathaeq knows it by its text, so for a scan without text set **Reading order** to **Right to left**.
4. Click **Print**, or click **Save as PDF** to save the pages as you see them there.

A PDF saved from the print window has the pages only, without links, bookmarks, form fields, attached files or signatures. To keep those, use [Save](10-save.md).

The window tells you what is not on the pages:

- **Hidden layers** are not printed, and what is on them is not in the saved PDF. A layer or a watermark that is only for the screen stays on the screen, and one that is only for print is printed. Some files decide with a formula (`/VE`) when something is shown. Wathaeq does not calculate it, so what depends only on such a formula is printed. Look at the preview first.
- **Comments and form fields** that their file does not mean for paper are not printed. The window says how many.
- **Damaged pages** are left out, and the others are printed. The window names them.
- **Pages with a very large picture** are left out too, and the window says so. A picture can have up to 72 million pixels. An A3 page scanned at 600 dpi and an A1 page at 300 dpi fit. For a larger one, scan it again at a lower resolution.
- **Pictures and fonts that cannot be drawn** can be missing or look different. Wathaeq looks for them once the preview shows, and the window names their pages as it finds them.
- **Parts that you marked but did not black out yet** can still be read. [Black them out](20-black-out.md) first. If you closed the black-out bar, the window tells you. The pages cannot be saved as a PDF.
- **A protected file** is printed as it is. Its saved PDF would be open to everyone, so you have to turn on **PDF without protection** first. If the author does not allow copying, the pages can only be printed.
- **A file that allows printing in low quality only** is printed as pictures of 150 dots per inch. A PDF saved from the print window has these pictures too, without text.
- **Parts that another app marked to be blacked out** can still be read. Such pages can be printed, but not saved as a PDF.

If you click **Print** or **Save as PDF** before all pages are checked, Wathaeq first finishes the check, for up to ten seconds. If it finds something, or if the time is not enough, the window tells you so and nothing is printed or saved yet. Click again to go on anyway.

Limits of printing:

- The window counts pages from the first one. In **Pages**, type these numbers, not page labels such as iv or A-3.
- The print window uses the margins in the PDF. [Change the paper size and margins](07-crop-pages.md) before printing.
- A page that is cropped is printed cropped, but the text outside the crop stays in the saved PDF. To take it out, [black it out](20-black-out.md).
- On Windows, each page goes to the printer as a picture of up to 600 dots per inch.
- On macOS and Linux, a print job uses one paper size: that of the first page, or the usual paper of the printer if it does not have that size. A larger page becomes smaller to fit.
- A PDF saved from the print window has no accessibility tags. A screen reader can read its words, but does not learn what is a heading, a list or a table.

If you close the window while a print job is held back, Wathaeq asks first, because nothing was printed. **Go back** returns to the print window, and **Close without printing** leaves without it. If another question follows and you keep the window open, the print window comes back. If saving failed, a line above it says why.

A document that does not allow printing is not printed, unless you opened it with its [owner password](19-file-password.md#good-to-know).

## Document Properties

Press <kbd>Ctrl+D</kbd> or choose **Document Properties** from the toolbar or command field. Scroll or use <kbd>Page Down</kbd> to review the current page size, file details, permissions, signatures and fonts. A subset contains only some of a font’s glyphs. A signature listed here has not been verified.

When editing is allowed, change **Title**, **Author**, **Subject** or **Keywords**. Separate keywords with commas. Choose **Apply**, then save the file. This updates the PDF information and any existing XMP metadata together. Press <kbd>Esc</kbd> to discard changes before applying them.

Changing properties invalidates existing digital signatures. Review the warning before enabling editing and save a separate copy to keep the signed original.
