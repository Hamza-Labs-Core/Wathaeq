# File password

Give the file you save a password. Without it nobody can open the file, in Wathaeq or in another PDF app.

## Save with a password

1. Click the shield in the toolbar, then **File password**. Or press <kbd>Ctrl+K</kbd> and run **File password**.
2. Type the password twice under **Password to open the file**.
3. Click **Save with a password**.

The new file goes where [Save](10-save.md#where-the-file-goes) puts it. **The file you opened has no password.** Neither has a copy you saved on an earlier day, such as `report-edited.pdf`. If they are private, delete them or keep them in a safe place.

As long as the file stays open in the window, every later save has the same password.

**Wathaeq does not keep the password.** If you forget it, nobody can open the file, and we cannot help. Don't send the password in the same message as the file.

If a note says that some other apps may not open the file with your password, choose another one: only Arabic letters, or only Latin letters and digits. The note appears for an Arabic password that ends in a digit or a sign, or that has Latin letters in it. Wathaeq itself opens the file.

## Limit what people may do

Take a tick away under **People who open it may**:

- **Print**
- **Copy text and pictures**
- **Change the pages and what is on them**
- **Add comments and fill in forms**

Two more fields appear. Type another password there. With that password a PDF app can lift the limits. To let everyone open the file, but with limits, leave the password for opening empty. If the file already has a password for opening, type it again, or remove it first.

The limits are a request to the app that opens the file, and some apps don't follow them. Only the password for opening keeps people out.

## Take the password away

Open **File password** again and click **Remove the password**. The next file you save has none. A file that was saved before keeps its password.

## Good to know

- The file is encrypted with AES-256. Some old PDF apps cannot open it.
- The whole file is written anew, as with **Compact save**. A signed file loses its valid signatures, and Wathaeq asks before it saves.
- Extracted pages, split files and exported pictures have no password.
- Reopen **File password** and enter the owner password to **Lift limits**. The opening password alone cannot change them. Set new passwords and limits or choose **Remove the password**, then save.
- Earlier copies can still open without a password. Check the names Wathaeq lists and choose **Show in folder** to review them. Wathaeq never deletes these copies.

## Protect a copy with certificates

1. Press <kbd>Ctrl+K</kbd> and choose **Protect a copy with certificates**.
2. Choose whether this person may print, copy, edit, or comment and fill forms. Select **Add certificate** and open their CER, CRT or PEM file. Use a current RSA certificate of at least 2048 bits that allows key encryption.
3. Check the name and SHA-256 fingerprint with the person through a trusted channel. Wathaeq does not verify their identity or check for revocation. Repeat for each person, including yourself if you need access.
4. Review the list. To start over, choose **Clear**. Select **Save protected copy** to write a separate AES-256 PDF. This list applies only to that copy.

Only someone with a matching private key can open the copy. Print, copy and editing limits depend on the reader honoring them. Keep the private key safe and never send it with the file.

## Open a certificate-protected PDF

Wathaeq shows how many recipients there are and the issuer and serial numbers it can read. Enter the private key passphrase if needed and choose **Choose key and open**. Select a P12 or PFX identity, or a PEM private key.

- For P12 or PFX, use a file with one private key and a matching certificate. If an older file fails to open, export the identity again using PBES2 with AES-256-CBC, PBKDF2-HMAC-SHA-256 and a SHA-256 integrity check (MAC). Wathaeq also accepts AES-128-CBC or AES-192-CBC and SHA-384 or SHA-512.
- For an encrypted PEM key, use PKCS#8 with PBES2. If the PEM file has no certificate, select the matching certificate when asked.

The reader supports Adobe public-key files using AES-256 and the adbe.pkcs7.s5 filter. A different certificate, a missing key or an unsupported encryption method will leave the file locked. Automatic recovery of unsaved changes is unavailable for these files. Save your changes in a new protected copy.
