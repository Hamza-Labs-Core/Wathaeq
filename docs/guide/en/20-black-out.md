# Black out for good

Remove names, numbers, pictures or anything else from a PDF before you share it. What you mark is taken out of a copy of the file, and a black box is in its place. The file you opened does not change.

## Black out parts of a file

1. Press <kbd>Ctrl+K</kbd> and run **Black out for good**. The button is also in the bar that **Comments** opens.
2. Drag over the words. To mark a picture or an empty part of the page, start the drag beside the text.
3. Click **Black Out and Save a Copy**.

For `report.pdf` the new file is `report-redacted.pdf`, in the same folder. If that name is taken, it is `report-redacted-2.pdf`. It opens in a tab of its own, with a line that says what was removed.

**Look through the new file before you share it.** Send or print the new file, not the one you started from. While your marks are on the page, Wathaeq does not print it, because nothing is taken out yet.

## Mark faster

- Select words first and then run the command. They are marked at once. This works for the search result that is showing too, so you need no mouse.
- To mark a name everywhere, search for it and click **Mark every search result**. A name that is divided at the end of a line, a cell or a page is marked too, if it is clear that both parts belong together.
- After that, the bar names the pages that you have to look through yourself. There, text lies over other text or isn't in plain lines, as with a watermark, a header printed over a heading, turned text, or a large first letter over several lines. Or some letters can't be read, the name may go on in another line, column or page, there was no time to look for such names, or the page is a picture, such as a scan, or mostly one.
- When you change the pages, they are checked again, and **Black Out and Save a Copy** waits for that.
- What can still be missed without a word from the bar: a name that is written in another way, words inside a picture or drawn as shapes on a page that also has other text, a divided name in columns with less room between them than about three quarters of the letter size, a name that goes on after a page with other words in between, a word cut without a hyphen that goes on in another column or page, and a text of up to four characters that is cut without a hyphen inside a longer word or number. Look through every page before you make the file.
- A mark over words is as high as their letters and ends before the lines above and below. A letter is removed whole, even when only a part of it is in a mark.
- Click a mark to take it away. **Remove the last mark** or <kbd>Ctrl+Z</kbd> takes back the last step.
- Closing the bar keeps the marks while the file is open. When you close the file without making the new one, Wathaeq asks first. If Wathaeq or the computer stops before that, you can [get the marks back](10-save.md#if-wathaeq-stops-before-you-save) the next time. They also stay on their pages when you add page numbers, a watermark or comments, fill in a form, or add and move pages.
- When you rotate, crop or replace a page, its marks go away. So do marks on a header, footer, page number, Bates number or watermark that you change or remove. The bar then says how many marks were removed. Mark those places again. Before it makes the new file, Wathaeq asks you once more to check that everything is marked: click **Cancel** to go back to your marks, or **Save the Copy**.
- The marks of a deleted page go with it. If you undo that, the page comes back without them, and the bar counts them.

## What is removed

- Letters that are in a mark or reach into it, also invisible ones, such as the text behind a scan.
- The marked part of a picture. A picture that Wathaeq cannot change in part is removed whole, and the line at the top says so.
- Lines and shapes. A shape that ends or bends in a mark is removed whole, and the line at the top says so.
- What a cropped page hides beyond its edges, on the pages with a mark. That includes the hidden part of a picture.
- Comments, links and form fields that a mark touches, with the replies and the values. If a field is also shown in another place, it is empty there afterwards.
- The outline, the attached files, and the hidden layers, form fields and comments of the whole file, unless you keep them.
- Text, drawings and pictures on the marked pages that a frame hides completely.
- Letters in the fonts inside the file that are no longer used anywhere.
- Private data that other apps stored in the file.
- Earlier versions of the file that were still inside it.
- The title, author and other document information of the whole file, its scripts, and the names of places that links go to. The links still work.
- The order for reading articles through several pages, and what a print shop stored for each page.
- The reading structure of the whole file, which can repeat removed words. Screen readers can then find it harder to read the new file in order.

Wathaeq reads the marked pages again before it saves. If it cannot be sure that everything under the marks is gone, it makes no file, and tells you or asks about those pages.

## Outline, attached files and hidden parts

Wathaeq does not search these parts for what you marked, so it leaves them out. If your file has them, the bar shows a choice for each once something is marked: **Keep the outline**, **Keep the attached files** and **Keep hidden layers, form fields and comments**. Turn one on only if you know that it does not repeat what you black out.

A form field is hidden when it has a value but no box on any page, or when its box is hidden, not shown on the screen, or outside the page. A field without a box is removed. One with a hidden box stays, but it is empty. A comment is hidden when it is set to hidden, has no size, or lies outside the page.

Black-out uses the default layer settings in the file. Changes you make in **Layers** affect only the screen. Show all relevant layers and mark sensitive content before saving. Check the saved copy carefully. Everything on a hidden layer is removed, on pages without a mark as well, and the line at the top says from how many layers. That includes a comment on such a layer that Wathaeq does not show, even if another app shows an icon for it. If something on a page cannot be taken off its hidden layer safely, the bar names that page.

## When a page cannot be read well enough

The bar names the page and offers **Save This Page as a Picture**. The page then becomes one picture with the black boxes in it, and nothing else of the old page stays. It looks the same, but its text can no longer be selected or searched, and its links and form fields are gone. Click **Cancel** to go back to your marks. No file is made then.

A page with a part that Wathaeq cannot show does not become a picture, because that part would be missing. Examples are a form field with a value, or a comment, whose look is not stored in the file. The same holds when a font inside the file is damaged, or when a font is not in the file and its letters, such as Arabic ones, cannot be shown without it.

## What to check yourself

- On a page that has no mark, everything you can see stays, also when the same words are on it. Hidden layers, form fields and comments go there too, unless you keep them.
- The length of a black box shows about how long the word was. The words after it stay in place, or move by half a point at most.
- In a line that is spread to both edges, the spaces between the other words can also show about how long the removed words were.
- A plain surface or a line that runs through a mark and goes on beyond it stays, with the black box on top. An example is the background of a page.
- The names of layers and of form fields, and names used as page numbers, are not searched.
- If the same picture or drawing is also shown in another place of the file, it stays there. The line at the top says so.

## Good to know

- On dark pages a black box has a lighter colour or a thin line around it, so that you can see it. That is only on the screen: in the file the box is black.
- The new file is not signed, because its contents differ from what was signed.
- If the file is encrypted, [give the new one a password](19-file-password.md), or turn on **Confirm saving an unencrypted Compact copy** first.
- Some files have parts that are small in the file and unpack to far more than any page needs. Wathaeq cannot read them safely, so it blacks out nothing in such a file, says so, and makes no new file.
- If the author of a file limits what may be done with it, Wathaeq does not black out anything in it, unless you opened it with its [owner password](19-file-password.md#good-to-know).
