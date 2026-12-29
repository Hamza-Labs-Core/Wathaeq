# Open a PDF

## Start a new PDF

Choose a command on the welcome screen or the toolbar. You can also press <kbd>Ctrl+K</kbd> and search for the command.

- **New Blank PDF…** (<kbd>Ctrl+N</kbd>) lets you choose the paper size and page count. Select **Landscape** for wide pages or leave it off for portrait.
- **New PDF from Pictures…** lets you choose several JPEG, PNG, lossless WebP or baseline TIFF files at once. Each picture becomes one page. Check the numbered list because the file picker may sort your selection. Select a picture and use **Move up** or **Move down** to change its position.
- Leave **Fit page size to each picture** on for pages of different sizes. Turn it off to center each picture on A4, Letter, Legal, A3 or A5 paper. Choose the orientation and set the margin in millimetres. JPEG pictures keep their original quality.
- Choose **Create** to open a new unsaved tab. Your other tabs stay open. Press <kbd>Ctrl+S</kbd> to choose a name and folder with **Save As**.

## Open a file

- Double-click a PDF file linked to Wathaeq.
- Start Wathaeq with the file: `wathaeq report.pdf`.
- Click **Open a file** in the toolbar, or press <kbd>Ctrl+O</kbd>, and choose one or more files. Each file opens in a tab of its own. See [Several files](16-several-files.md).
- Drop one or more files in the reader. Each file opens in its own tab.
- If Wathaeq is open with no file, type the path of the PDF under **No PDF document open** and press <kbd>Enter</kbd>, or click **Open**.

A path in quotes works too. The largest file is 512 MB.

## Open books and Markdown

Press <kbd>Ctrl+O</kbd> and choose a PDF, an EPUB 2 or 3 book, a CBZ comic or a UTF-8 Markdown file. You can also drop it into the reader. Each file opens in a separate tab.

Wathaeq lays out the text locally. The book’s contents or the Markdown headings become bookmarks. Styles and page breaks may differ from the original. Scripts stay inactive and remote pictures are skipped. CBZ pages follow the numbers in their names, so page 2 comes before page 10. Each PNG, JPEG or WebP picture becomes a page.

Search and add comments as usual. Choose **Save As** to keep a PDF copy in a location you choose. Keep the original if you want to edit the Markdown or book later. From a terminal, use `wathaeq export-pdf -o book.pdf book.epub`.

Markdown files can be up to 16 MiB. EPUB and CBZ archives can contain up to 8,192 entries with a total expanded size of 256 MiB and up to 64 MiB per entry. Encrypted archives and unsafe entry names cannot be opened.

## Open a recent file

When Wathaeq is open with no file, **Recent files** lists the files you opened last, newest first, also those you saved under a new name.

- Click a file to open it.
- Click the pin beside a file to keep it at the top of the list. Click it again to let it go.
- **Clear list** removes all files that are not pinned. The files themselves stay where they are.
- With the keyboard, press <kbd>Tab</kbd> until the list has the focus. [These keys](21-keyboard-shortcuts.md#recent-files) work there.

While a file is open, press <kbd>Ctrl+K</kbd> and type a part of the name or folder of a recent file.

A file on a slow drive says **Opening…** until the drive answers. If you open another file meanwhile, that one opens instead.

**Not found** means that the file was moved, renamed or deleted, or that its drive is not connected. If you click it, Wathaeq asks whether to keep it in the list.

Files in the temporary folder of your computer, such as an attachment opened from a mail, are not listed.

The list stays on this computer. It holds the names and folders of the files, not their contents.

## A file with a password

A box says **Password-Protected Document**.

1. Type the password under **Enter document password**. The eye at the end of the field shows what you typed.
2. Press <kbd>Enter</kbd> or click **Unlock**.

If the password is wrong, the box says **Incorrect password. Please try again.**

You can read such a file, but its saved copy has no password unless you give it one. See [An encrypted file](10-save.md#an-encrypted-file).

## If the file does not open

- A message box says why, for example **Failed to open PDF**. Close it and check that the file is a PDF and that you may read it.
- If you typed a path in the window, the reason appears in a line above the page, in English. Fix the path and try again.

## If only part of the file is shown

A very large or very complex file can reach a safety limit, such as 20,000 pages. A line then says **Safety limit reached. Pages shown: X of Y.** You can read the pages that are shown, but you cannot change or save the document. Your file is not changed.

## Close a file

Click **Close** in the title bar. If you have unsaved changes, Wathaeq asks **Save changes to “name.pdf” before closing?** with the name of your file. Choose **Save**, **Keep editing** or **Discard changes**. See [Save](10-save.md).
