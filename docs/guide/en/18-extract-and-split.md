# Extract and split

Make new files out of the pages of a PDF. The file you opened does not change, and a new file never replaces one that exists.

In **Organize mode**, open the inspector with **Inspector** and go to **Extract and Split**. Or press <kbd>Ctrl+K</kbd> and run **Extract pages or split the file**.

## Extract pages to a new file

1. Select the pages. Or type them in the first field, like `1-3, 5`. They come out in the order you type.
2. Click **Extract to a New File**.

For `report.pdf` the new file is `report-pages.pdf`, in the same folder. If that name is taken, it is `report-pages-2.pdf`.

## Split the file

Choose where to split:

- **Every few pages.** Type how many pages each file gets.
- **At outline titles.** Each file starts at a title of the outline and has its name.
- **By file size.** Type the largest size in megabytes. A single page that is larger gets a file of its own.
- **By page ranges.** Type the pages of each file with semicolons between, like `1-3; 4-9`.

Then click **Split into New Files**.

The files go in a new folder next to the PDF, such as `report-parts`. While they are written you can keep reading. **Stop** ends the work and removes the files made so far.

## What the new files have

- Your changes are in them, even if you have not saved yet.
- Links, comments and form fields of the pages come along.
- What is only on other pages stays out. If Wathaeq can't read part of a page, it leaves nothing out there, and the line at the bottom says that content from other pages may be in the file.
- Layers that are off stay off.
- A digital signature covers the whole original file, so it is not valid in a new one.
- If the file is encrypted, turn on **Confirm saving an unencrypted Compact copy** first. The new files have no password.
- If the author of the file does not allow copying from it, Wathaeq does not extract its pages.

## Make a smaller copy

1. In the inspector, go to **Smaller Copy**. Or press <kbd>Ctrl+K</kbd> and run **Make a smaller copy**.
2. Click **Make a Smaller Copy**. You can keep reading while it is made. **Stop** ends the work, and no file is made.

For `report.pdf` the copy is `report-smaller.pdf`, in the same folder. The line at the bottom shows both sizes. If the copy would not be smaller, Wathaeq says so and makes no file.

- Photos get less detail: 150 pixels per inch at the size they have on the page. That is enough for the screen and everyday printing. A photo that already has no more than that can be saved again with somewhat less quality.
- On a scanned page the text is part of the picture, so it gets less detail too. Keep the original if you need small print or want to have the text recognized later.
- Other text, drawings, links and form fields stay as they are. So do pictures that Wathaeq cannot make smaller safely.
- A signed file says so before you start: the copy is not signed. The file you opened keeps its signature.
- Changes you have not saved yet are in the copy.
- A [password you give the file](19-file-password.md) is in the copy too. If the file is encrypted and you give it no password, turn on **Confirm saving an unencrypted Compact copy** first.
