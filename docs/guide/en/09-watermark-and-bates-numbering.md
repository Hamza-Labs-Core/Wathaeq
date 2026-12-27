# Watermark and Bates numbering

A watermark can be text, a picture or a page from another PDF. You can also put a solid color behind the page. Bates numbering stamps a number at the bottom of each page, in order.

Both work on the selected pages. With nothing selected, they work on all pages.

In **Organize mode**, open the inspector with **Inspector**.

## Add a watermark

1. Under **Watermark**, type the text. The text is `CONFIDENTIAL` until you change it, or `سري` when Wathaeq is in Arabic. Short text is drawn large and long text is made smaller, so it spans the page.
2. Move the **Opacity** slider. It goes from 5% to 100%.
3. Choose the angle: **-45°**, **0°** or **45°**.
4. Click **Behind content** to print the watermark under the text. Click **Tile across the page** to repeat it over the whole page.
5. Click **Apply Watermark**.

The status bar says **Watermark added. Changes haven't been saved yet.** The watermark appears on the pages in the grid.

After you save, search finds the text of the watermark. Arabic text is written with a font that is saved inside the PDF, so it looks the same on every device.

## Add a picture or a page background

1. Under **Watermark**, choose **Picture** to open a PNG, JPEG, WebP, TIFF or unlocked PDF. For a PDF, enter the **Source page** number, starting at 1. A transparent PNG keeps its clear areas.
2. Adjust **Size** and the two **From center** sliders. At 100%, the picture fits within half the page width and height. Positive offsets move it right and down. **Tile across the page** uses a fixed grid instead. Choose an angle and turn on **Behind content** to put a logo under the page text.
3. For a solid fill instead, choose **Background** and enter six hexadecimal digits, such as `#CDE9FF` for pale blue. The color fills the page behind its contents. An opaque scan or white rectangle can hide it.
4. Set **Opacity**. Choose **Preview** to see the first selected page, or page 1 if nothing is selected. Preview again after changing a setting. Only **Apply** changes the document.

Use <kbd>Tab</kbd> and <kbd>Shift+Tab</kbd> to move between controls, the arrow keys to adjust sliders, and <kbd>Space</kbd> or <kbd>Enter</kbd> to activate a button. Choose **Text** to return to the text watermark.

## Add Bates numbers

1. Under **Bates Numbering**, type the prefix. It is `DOC-` until you change it.
2. Click **Apply Bates Stamp**.

The pages are numbered in six digits: `DOC-000001`, `DOC-000002`, and so on. The numbers always start from 1.

## Remove all watermarks and numbers

Click **Clear all added overlays**. It removes every watermark, background, Bates number, [page number and header](17-page-numbers-and-headers.md) that you added since you opened the file. Text that is part of the page itself stays.

## Undo

Click **Undo** or press <kbd>Ctrl+Z</kbd>.

## Save

The watermark and the numbers are in the document, not in a file, until you save. See [Save](10-save.md).
