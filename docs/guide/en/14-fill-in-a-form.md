# Fill in a form

When a PDF has fields to fill in, a bar over the page says **This is a form you can fill in here.** and how many required fields are still empty.

## Make a fillable form

1. Go to the page and choose **Edit form** or press <kbd>Ctrl+Shift+F</kbd>. Give the field a unique, descriptive name without periods. Screen readers announce this name.
2. Choose **Text**, **Check box**, **Drop-down**, **Date** or **Signature**. For a drop-down, enter choices separated by commas.
3. Enter four numbers separated by spaces. For example, `36 72 144 24` puts a box 36 points from the left and 72 from the top, 144 points wide and 24 high. There are 72 points in an inch. Choose **Add**.
4. To change a box, enter its exact name on the same page. Choose **Move field**, enter the new position and size, then choose **Move**. To delete it, choose **Remove field** and **Remove**. Undo reverses either change.

Close the editor, try <kbd>Tab</kbd> and save a copy. Fields run across each row, starting at the right when you edit in Arabic. No scripts are needed. Other readers show dates as text such as `2027-03-25`. A signature field is a box for a digital signature. Save the file and open the saved one to [sign in it](15-sign-with-a-picture.md#sign-in-a-signature-box).

Use an unsigned, unprotected PDF. Editing supports individual fields on existing PDF pages. Grouped fields and Adobe XFA forms cannot be rearranged here.

## Fill in the fields

- Click a field, or press <kbd>Tab</kbd> to go to the first one. <kbd>Tab</kbd> goes on to the next field and <kbd>Shift+Tab</kbd> goes back.
- **Text.** Type, then press <kbd>Enter</kbd> or <kbd>Tab</kbd>.
- **Check boxes and choices.** Click, or press <kbd>Space</kbd>.
- **Lists.** Press <kbd>↑</kbd> and <kbd>↓</kbd>, or click to open the list. The first letter of a choice finds it.
- **Dates.** Type the date, or click **Choose a date** for a calendar. <kbd>↑</kbd> and <kbd>↓</kbd> change the day, <kbd>Page Up</kbd> and <kbd>Page Down</kbd> the month.

Press <kbd>Esc</kbd> to leave a field without changing it.

Click **Next required field** in the bar to go to the next one that is still empty.

## If a value does not fit

Some fields accept only a date, a number or a set number of digits, or a limited number of characters. The bar then says what the field needs, and your text stays there until you correct it or press <kbd>Esc</kbd>.

## Exchange form data with Acrobat

Use the same blank PDF for everyone. Each person can return a small data file containing their answers. Keep these files private.

1. Fill in the form and press <kbd>Tab</kbd> to finish the last field.
2. Choose **Export form data** on the form bar. Save the file with the ending .xfdf or .fdf. In Acrobat, open a copy of the same form and import the data file.
3. To bring answers back from Acrobat, export them there as XFDF or FDF. Open the matching form in Wathaeq and choose **Import form data**. Select the data file.
4. Review the changes before you save the PDF. Use **Undo** once to reverse the entire import.

To collect answers in a spreadsheet, export each filled copy with the ending .csv. Keep the header from the first copy and add the answer row from each subsequent copy. CSV is for export only.

Wathaeq matches fields by name. A missing or repeated name, a locked field, an invalid choice, the wrong kind of value or too many characters can prevent an answer from being applied. The report names each rejected field and explains why. Use <kbd>↑</kbd> and <kbd>↓</kbd> to read the report and <kbd>Esc</kbd> to close it. Other valid answers are applied together.

Passwords, file selection fields and fields the author excluded from export stay out of the data file. Wathaeq never runs scripts in imported data.

## Start again

Click **Clear form** to empty every field. **Undo** brings the values back.

## Save

Press <kbd>Ctrl+S</kbd>. The values are saved in a new file and other PDF readers show them. See [Save](10-save.md).

## What to know

- Wathaeq updates sums, products, averages, minimums, maximums and simple arithmetic when you change a field. It never runs scripts. Check the fields named in the bar when a calculation or custom check cannot be completed.
- A form in Adobe's XFA format cannot be filled in, unless the file also holds an ordinary form. Filling in the ordinary form removes the Adobe copy, because it would keep the old values. A bar asks before the first change.
- If no font here has a letter of a list's choice, the page shows a question mark in its place. The value itself is saved whole, and apps that have the letter draw it.
- If the file is signed or certified, a bar says what filling it in would break before anything changes.
