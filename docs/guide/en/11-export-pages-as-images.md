# Export pages as images

Export writes each page as a picture file. The PDF does not change. The pictures show your changes, even if you have not saved them.

## Copy or save part of one page

1. In **Organize mode**, select one page and open **Inspector**. Under **Visual Page Crop**, the preview shows the first selected page.
2. Choose **Draw picture frame** and drag across the preview. Drag the corners to resize the frame or the middle to move it.
3. With the keyboard, press <kbd>Tab</kbd> to reach the frame. The arrow keys move it. Hold <kbd>Shift</kbd> and use the arrows to move its right and bottom edges. The four margins are announced as percentages.
4. Choose **Copy picture** to paste it into another app, or **Save PNG** to write a new file beside the PDF. The status bar gives its name.

The picture uses the original colors at 300 dpi, even on dark paper or at low zoom. The PDF stays unchanged. **Apply Visual Crop** changes the document, so skip it when making a picture.

## Export

1. In **Organize mode**, open the inspector with **Inspector**.
2. Find **Export Pages as Images**.
3. Choose the format: **PNG**, **JPEG** or **WebP**.
4. Choose the resolution: **72**, **150**, **300** or **600** dpi. A higher number gives a bigger, sharper picture.
5. Click **Transparent background** for a picture with no background. Choose PNG or WebP for this, because JPEG has no transparency. Click **Grayscale** for a picture without colors.
6. Click **Export Images**.

The export runs in the background. The status bar says **Exporting pages in background…**, then **Exported N page images** and the name of the first file.

## Which pages

- With pages selected, Wathaeq exports only those pages.
- With nothing selected, it exports every page.

## Where the files go

The files go beside the PDF, one per page, named after it with the page number. For `report.pdf` the first page is `report-page-0001.png`.

If images with the same names are already there, Wathaeq asks once, before it writes anything:

- **Keep both** gives the new images free names and leaves the old ones as they are.
- **Replace** writes over the old images.
- **Cancel**, or <kbd>Esc</kbd>, exports nothing.

The file you opened and the files you inserted are never replaced.

## If a picture is incomplete

A very complex page can be drawn only in part, or at a lower resolution. The status bar then ends with a warning. Your PDF is not changed.

## Save text or embedded pictures

Press <kbd>Ctrl+K</kbd> and run **Extract pages or split the file**. In **Extract and Split**, choose the pages before saving.

- For all pages, clear the first field and the thumbnail selection.
- For selected pages, leave the field empty and select thumbnails.
- To use a range instead, type it in the first field, for example `1-3, 5`.

Press <kbd>Tab</kbd> to reach **Save text…** or **Save pictures…**, then press <kbd>Enter</kbd>. The result gives the count and destination or explains a problem.

**Save text…** writes a UTF-8 file such as `report-text.txt` beside the PDF. Arabic lines keep their reading order. Scans need a text layer.

**Save pictures…** saves embedded JPEG or PNG pictures in a new folder such as `report-pictures`. A shared picture is saved once. For a picture of each complete page, use **Export Images** above.

Both commands keep existing files and folders. A second export gets a name such as `report-text-2.txt` or `report-pictures-2`.

If you close during a split or image export, check the number written. For size-based splits the total is unknown. Choose **Finish and close** to wait or **Stop and close** to cancel the remaining work. Press <kbd>Esc</kbd> to stay.

## Export to Word, Excel or PowerPoint

Press <kbd>Ctrl+K</kbd> and choose **Export to Word, Excel or PowerPoint**. Use <kbd>Tab</kbd> to reach the format, then press <kbd>Enter</kbd>. The new file includes all pages and current edits. It has no PDF protection. The export runs locally.

| Format | What you can edit |
| --- | --- |
| Word (DOCX) | Paragraphs, headings, tables and pictures in Nosos or Word |
| Excel (XLSX) | Text and numbers on one sheet per page in Jadawel or Excel |
| PowerPoint (PPTX) | Text, tables and pictures on one slide per page in Shara2e7 or PowerPoint |

Arabic paragraphs start on the right. Sheets with mostly Arabic text run from right to left. Check column boundaries, reading order and picture positions, especially on complex pages. Recognize the text in scans before exporting editable text.

In a terminal, use `wathaeq export-office --format docx -o report.docx report.pdf`. For spreadsheets and slides, change both occurrences of `docx` to `xlsx` or `pptx`. Only use `--allow-decrypt` for a protected input when you have permission to save an unencrypted copy.

## Export books, text and archival copies

Press <kbd>Ctrl+K</kbd>, type **EPUB** and choose **Export EPUB, CBZ, Markdown, text or HTML**. Press <kbd>Tab</kbd> to reach the format and <kbd>Enter</kbd> to save a new copy. Look beside the original for a name such as `report-export.epub`.

- **E-book (EPUB)** creates an EPUB 3 book with reflowable text, pictures and a table of contents. Check the reading order and picture positions.
- **Comic book (CBZ)** saves each page as a PNG picture. Text in those pictures cannot be searched.
- **Markdown (MD)**, **Plain text (TXT)** and **Web page (HTML)** export the text. Use text recognition first for scans.
- For an archival copy, choose **Check or save PDF/A** in the command field, then **Save PDF/A-2b copy**. This requires Java and a local veraPDF CLI JAR configured with `WATHAEQ_VERAPDF_JAR`. Wathaeq saves the copy only if validation passes. The copy drops signatures and encryption and may use page images.

From a terminal, use `wathaeq export-epub -o book.epub book.md`, `wathaeq export-cbz -o comic.cbz comic.pdf`, `wathaeq export-text --format md -o notes.md book.epub` or `wathaeq export-pdfa -o archive.pdf book.pdf`. Replace `md` with `txt` or `html` for the other text formats.
