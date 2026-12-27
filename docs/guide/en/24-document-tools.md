# Contents, batch actions and accessibility

Open a PDF and press <kbd>Ctrl+K</kbd> to find these commands. Use <kbd>Tab</kbd> to move between controls, <kbd>Space</kbd> to change a checkbox and <kbd>Esc</kbd> to close the panel. Scroll long reports with <kbd>Page Down</kbd> and <kbd>Page Up</kbd>.

These tools write new copies. Keep signed originals because changing a PDF can invalidate its signatures.

## Make a contents page

1. Choose **Contents page and bookmarks**.
2. Select **Append bookmarks from text headings** to add titles to the outline. Wathaeq looks for heading tags first. Otherwise it estimates the levels from larger or bold type. Scans need a text layer.
3. Select **Insert linked contents at the beginning** to print the outline and page numbers on one or more new pages. Only bookmarks that lead to a page in this file are included.
4. Choose **Save new copy** and give the file a new name. Open it and follow a link to check the destination.

Arabic titles or an Arabic interface put the numbers on the left. Numbers count physical pages, including the new contents pages. When you move pages in Wathaeq and save, the numbers follow their destinations.

To review the headings first, make a copy with only the first box selected. Open the copy, edit its outline and run the command again with only the second box selected.

## Repeat steps on several files

Choose **Batch actions**. Enter one step per line. For example, enter `watermark Draft`, then `number`, then `protect`. For protection, enter the opening password in the separate field. Never type a password in the steps.

| Step | What it does |
| --- | --- |
| `watermark Draft` | Puts Draft on every page. Replace Draft with your own text. |
| `header Report` or `footer Review` | Centers the words at the top or bottom. |
| `number` | Adds the page number and total at the bottom. |
| `rotate 90` | Turns each page. You can also use 180 or 270. |
| `flatten` | Fixes comments and fields on the page. Fill in the form first. |
| `optimize` | Repackages the PDF to reduce its size. |
| `protect` | Requires the password when opening each copy. Put this last. |
| `export text` | Writes a text file instead of a PDF. Put this last. |

1. Use **Save steps as** to keep up to 64 steps in a new text file. Use **Load steps** to edit them and save under another name. The password stays out of this file.
2. Use **Choose PDFs** or **Choose folder**. Only PDFs directly inside that folder are included. The steps use the files on disk, so save any edits first.
3. Choose **Choose output folder and run**. Expect names ending in `-copy`, then `-copy-2` and so on when a name is taken. Existing files stay untouched.
4. Read the results. A failed file is listed with the reason and the next file still runs. Encrypted inputs need an authorized unencrypted copy first.

In a terminal, save steps with `wathaeq batch --steps "watermark Draft; number" --save proof.txt`. Run them with `wathaeq batch --workflow proof.txt -o copies invoices`. You can replace the folder name with several PDF paths. For a protection step, supply the opening password through the WATHAEQ_BATCH_PASSWORD environment variable for that run. A failed file gives the command a failure status after the other files finish.

## Check and repair accessibility

1. Choose **Check and repair accessibility**. Read the findings for this file. Each gives a suggested fix.
2. Enter a descriptive document title and the language of the text, such as `ar` or `en`.
3. Use **Next** and **Previous** to check the reading order. An untagged PDF gets proposed tags in drawing order. Use `P` for paragraphs and `H1` through `H6` for headings. Start with level one and avoid skipping levels.
4. Describe the purpose of each picture and give each field a short label. Check the page and item number in the report.
5. Confirm your review and choose **Save new copy**. The copy displays its title and uses the structure for tab order. Open it again and run the check.

Fix complex graphics, broken tag trees, missing fonts or incorrect reading order in the source document. For files over 20 pages, add bookmarks first. Wathaeq adds PDF/UA-1 identification after review when there are no known outstanding issues. The automated checks cover common barriers. Verify the result with a PDF/UA checker and a screen reader before publishing.
