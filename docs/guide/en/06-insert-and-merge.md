# Insert and merge

In **Organize mode**, open the inspector with **Inspector**. Use the section **Insert & Merge Documents** to add pages from other files.

## Insert pages from another file

1. To take only some pages of a PDF, type them under **Optional page range (e.g. 1-3)**, like `1-3` or `2, 5`. Leave it empty for all pages.
2. Click **Choose Files to Insert** and choose one or more files: PDFs, or pictures in PNG, JPEG, WebP or TIFF format.

The pages go in front of the first selected page. With nothing selected, they go at the start. A picture becomes a page of its own, on A4 size. Several files go in one after the other, in the order that the dialog of your system gives them. For an order of your own, use the merge queue below.

You can type the path of a file instead of choosing it. Then click **Insert Here**.

A page range works for one PDF file at a time. If one of several files cannot be read, none of them is inserted. You cannot insert or merge a PDF that needs a password to open.

## Drop files between the pages

1. Drag one or more files from a folder onto the page cards. A line shows where the pages will go. Near the upper or lower edge, the cards scroll.
2. Let go.

If the drive of the files is slow, a line above the page says **Waiting for…**, and you can go on. **Cancel** stops it. This is also true for files that you choose with a button.

- The pages are added once the drive answers. If you are writing on the page, filling in a field, naming a title, comparing files or have a question to answer, they come after that. They also wait until you put down the tool for highlights, notes or black-out marks, and until you let go of the mouse button on a page or in the page grid.
- If you add other files meanwhile, each file still goes where you put it.
- The pages you selected in the grid stay selected.
- An update waits until the files are added or you click **Cancel**. If you close the window with unsaved changes, the question tells you that files are still to come.
- If you moved or deleted pages, undid such a change, went to another file, or marked places to black out, nothing is added, and a line tells you why. The merge queue takes the files even if you changed the document.
- If the drive does not answer for about 10 seconds, a line says so, and nothing is added.

Places that you marked to black out stay on their pages when files are added at once.

Dragging files does not work on Linux with Wayland. Use **Choose Files to Insert** there.

## Merge files in order

1. Click **Add to the merge queue** and choose one or more files. They appear in a numbered list.
2. For some pages of a PDF only, type the page range first, and choose that one file.
3. Repeat for more files. A file with a page range shows the number of pages it adds.
4. Put the list in order with **Move up**, **Move down**, or by dragging a row. Click **Remove from the merge queue** to take a file off.
5. Click **Merge Queued In Order**. The pages of all the files are added at the end of your document.

## After you insert or merge

- The new pages are in the document, but not in a file yet. Save with <kbd>Ctrl+S</kbd>. See [Save](10-save.md).
- Wathaeq never writes over a file that you inserted or merged. See [Save](10-save.md#where-the-file-goes).
- You can undo an insert or a merge with **Undo**.
- If you take only some pages of a PDF, what is only on its other pages stays out. If Wathaeq can't read part of a page, it leaves nothing out there, and when you save, the line at the bottom says that content from other pages may be in the file.
