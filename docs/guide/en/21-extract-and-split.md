# Extract and split

Make new files out of the pages of a PDF. The file you opened does not change, and a new file never replaces one that exists.

In **Organize mode**, open the inspector with **Inspector: overlays and export** and go to **Extract and Split**. Or press <kbd>Ctrl+K</kbd> and run **Extract pages or split the file**.

## Extract pages to a new file

1. Select the pages. Or type them in the first field, like `1-3, 5`. They come out in the order you type.
2. Click **Extract to a New File**.

For `report.pdf` the new file is `report-pages.pdf`, in the same folder. If that name is taken, it is `report-pages-2.pdf`.

## Split the file

1. Choose where to split:
   - **Every few pages.** Type how many pages each file gets.
   - **At outline titles.** Each file starts at a title of the outline and has its name.
   - **By file size.** Type the largest size in megabytes. A single page that is larger gets a file of its own.
   - **By page ranges.** Type the pages of each file with semicolons between, like `1-3; 4-9`.
2. Click **Split into New Files**.

The files go in a new folder next to the PDF, such as `report-parts`. While they are written you can keep reading. **Stop** ends the work and removes the files made so far.

## What the new files have

- Your changes are in them, even if you have not saved yet.
- Links, comments and form fields of the pages come along.
- A digital signature covers the whole original file, so it is not valid in a new one.
- If the file is encrypted, turn on **Confirm saving an unencrypted Compact copy** first. The new files have no password.
- If the author of the file does not allow copying from it, Wathaeq does not extract its pages.
