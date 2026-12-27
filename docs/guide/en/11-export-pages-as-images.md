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

## Text

The window has no export to text. See [What is not supported yet](22-not-supported-yet.md).
