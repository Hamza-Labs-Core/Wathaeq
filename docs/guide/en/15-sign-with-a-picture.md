# Sign with a picture

Put a picture of your signature on a page: drawn, typed, or from an image file. **It is a picture, not a digital signature.** It does not prove who signed, or that the file did not change afterwards.

## Add your signature

1. Press <kbd>Ctrl+K</kbd> and run **Sign with a picture of your signature**, or click **Signature** in the toolbar.
2. Choose **Draw**, **Type** or **Picture**. Choose black or blue for a drawn or typed signature. **Clear** starts again.
3. Click **Add to the page**.

A picture can be a PNG, JPEG, WebP or TIFF file. If the handwriting font lacks a letter of a typed name, the panel names that letter. Draw the signature then.

## Place it

- Drag the signature to move it, and drag a corner to resize it.
- With the keyboard, the arrow keys move the selected signature.
- Click <kbd>Delete</kbd> to remove it. **Undo** and **Redo** work as usual.

## Keep it for next time

Turn on **Keep it for next time, only on this computer** to find the same signature the next time. It is off until you choose it. The picture is stored on this computer and is not sent anywhere. Turn it off to remove the stored picture.

## Save

The signature is saved with your other changes. See [Save](10-save.md).

## Sign in a signature box

Some files have a box that waits for a digital signature. It has a dashed line and says **Sign here**. To add such a box yourself, see [Fill in a form](14-fill-in-a-form.md#make-a-fillable-form).

1. Open a saved file without a password. Click the box, or open **Signatures** in the side pane, choose **Signature details** and pick the box in the list.
2. Write your name as it should show in the box. The reason and the location are optional. Without a name nothing shows on the page, and the signature still counts.
3. Choose your certificate, followed in the same PEM file by any intermediate certificates. Then choose the matching private key, a PKCS#8 PEM file without a password. Protect that file from other users.
4. Choose **Sign a copy** and a new file name.

The file you opened does not change. The signed copy opens and is checked right away. Several people can sign one after the other, each in a box of their own, and the earlier signatures stay as they are.

The signature is at the level **PAdES-B-B**. The time in it comes from your computer, and nobody confirms it.

## See whether a signature holds

Wathaeq checks the signatures when you open a file, on this computer and without the internet. The shield in the toolbar and a sign on each signature show the result. Click a signature on the page, or choose **Signature details**, to see who signed and why the result is what it is.

- **Valid signature.** Everything was confirmed: the signed part has not changed, you trust the certificate, the time is proven and the certificate was not revoked.
- **Not confirmed.** Something is missing. This does not mean that the signature is false.
- **Not valid.** The file was changed in a way that is not permitted, or the signature or its certificate does not hold.

To confirm who signed, choose **Choose trusted certificates** and select a PEM file with the root certificates that you trust. They count for this file until you close it. Compare the names and the serial number under **Certificate chain** with the ones you expect.

**Trusted timestamp** and **Revocation check** use only what the file itself carries. Many files carry neither, and then the result is **Not confirmed**. **Re-check** repeats the check. A file with unsaved changes is not checked: save it and open the saved file.

## Sign a file that has no box

In **Signatures** in the side pane, enter an optional reason and location. Select **Stamp first page** for a visible label at the upper left, or leave it off for a blank appearance. Choose **Sign a copy with PEM**, then the certificate, the private key and a new file name. Open the copy to check it.

From a terminal use `wathaeq verify-cert input.pdf --ca roots.pem` or `wathaeq sign-cert input.pdf --cert chain.pem --key private.pem --output signed.pdf --visible --reason Review --location Office`. Omit `--ca` to check without trusted roots.
