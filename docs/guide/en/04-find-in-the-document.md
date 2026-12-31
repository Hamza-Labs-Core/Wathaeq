# Find in the document

## Search

1. Press <kbd>Ctrl+F</kbd>, or click the search field **Find in document** in the toolbar.
2. Type the words, then press <kbd>Enter</kbd>.
3. Press <kbd>Enter</kbd> or click **Next match** for the next one. Click **Previous match** for the one before.
4. The status bar shows which match you are on, like **Match 2 of 7**. When there is none, it says **No matches**. It adds **some text could not be read** when a page has letters that the file does not identify. When there is no match, it also says on how many pages **a word can be missed**, because text there lies over other text or isn't in plain lines.

Wathaeq jumps to the page of each match and marks every match on it. The current match has a brighter mark.

## Search results and options

The **Search results** panel opens under the toolbar. Choose either or both options. Changing an option searches again.

- **Whole words only** finds `cat` but skips `cats` and `bobcat`.
- **Exact letters** distinguishes `Cat` from `cat`, أ from ا, ة from ه, ى from ي, and عِلْم from علم. Include the vowel marks you want to match.

Rows appear as pages are searched. Each shows the page number and nearby text. Click a row, or press <kbd>Tab</kbd> until the list has focus. Use <kbd>↑</kbd> and <kbd>↓</kbd> to jump between matches and <kbd>Enter</kbd> to return to the selected match. Press <kbd>Esc</kbd> in the list to close it. A plus sign after 10,000 means there are more matches. Narrow the search to see them.

## Search in many files

1. Press <kbd>Ctrl+K</kbd> and choose **Search in many files**. You can also use the folder button in the search results.
2. Choose **Choose folder**. Turn on **Subfolders** to include PDFs inside its folders.
3. Type the words. The same Arabic spelling rules apply as in the open document. Choose **Whole words** or **Exact letters** if needed, then press <kbd>Enter</kbd> or choose **Search**.
4. Results appear as the search runs. Click a match, or use <kbd>Tab</kbd> to reach the list, the arrow keys to choose a row and <kbd>Enter</kbd> to open the PDF at the highlighted match.

**Stop** keeps the results already found. Press <kbd>Esc</kbd> in the panel to stop and close it. The list names locked and unreadable files and flags partial results, including files with more than 10,000 matches. Search reads saved files on disk. Save your changes and search again if the open copy differs.

## Writing the search

By default, you do not need to write the text exactly as it appears:

- Capital letters and small letters are the same.
- Arabic diacritics and tatweel are ignored. The forms of alef are the same letter. So are ى and ي, and so are ة and ه.
- Eastern Arabic digits and Western digits are the same: `٢٠٢٦` finds `2026`.
- Words that follow each other are found on two lines as well.
- Straight and curved apostrophes are the same, and so are the different kinds of hyphen.

## Search from the command field

1. Press <kbd>Ctrl+K</kbd>.
2. Type the words. The first row of the list says **Find “…” in the document**.
3. Press <kbd>Enter</kbd> to run it.

## Copy what you found

Click **Copy** or press <kbd>Ctrl+C</kbd> to copy the text you selected. See [Read a PDF](03-read-a-pdf.md#copy-text).

There is no Replace. Wathaeq does not change the text of a page.

## Recognize text in scanned pages

1. Press <kbd>Ctrl+K</kbd>, type OCR and choose **Recognize text in scanned pages (OCR)**.
2. Choose the current page, selected pages or all pages. For a range, select pages in the organizer first. Use <kbd>Tab</kbd> and <kbd>Enter</kbd> to choose, or **Stop** during recognition.
3. Open the searchable copy beside the original. Press <kbd>Ctrl+F</kbd> to find words. You can select and copy them. Save and Save As retain the invisible text.

Recognition runs on your device without uploading anything. On a page with hardly any text, the whole page is read. On a page that has text already, only the pictures are read, and a word that the page has in the same place is not added again. A picture in a round or slanted frame counts as the rectangle around that frame. Pages with text and no pictures are skipped. The original stays intact. Digital signatures lose validity in the copy. Check the words against the picture, especially names and numbers. Handwriting, photographs, unfamiliar fonts and faint or touching letters can produce wrong or missing words.

From a terminal, use `wathaeq ocr input.pdf --pages 2-5 -o searchable.pdf`. Omit `--pages` for the whole document.

## Recognition sample results

These are small synthetic tests of the recognizer, using fonts also used for its letter samples. They do not predict accuracy on paper scans. The tests render connected 12-point lines at 25 or 50 pixels per em, with an extra 38-pixel line. The degraded line has a 1 in 80 slope, a 3 by 3 blur and one black pixel every 503 pixels. Character error rate (CER) counts insertions, deletions and substitutions divided by reference characters, excluding spaces. Word accuracy uses one minus the same error rate on whole words. Words are compared in picture order with letters in reading order.

| Sample | CER | Word accuracy |
| --- | --- | --- |
| Noto Naskh Arabic, 300 dpi | 0/23 (0%) | 6/6 (100%) |
| Noto Naskh Arabic, 150 dpi | 0/23 (0%) | 6/6 (100%) |
| Noto Naskh Arabic, 300 dpi degraded | 2/23 (8.7%) | 4/6 (66.7%) |
| Noto Naskh Arabic, 38 pixels | 2/35 (5.7%) | 6/7 (85.7%) |
| Alexandria Arabic, 300 dpi | 0/21 (0%) | 6/6 (100%) |
| Alexandria Arabic, PDF and both digit sets | 0/20 (0%) | 5/5 (100%) |
| Alexandria English and digits | 1/13 (7.7%) | 2/3 (66.7%) |
