# Encrypted index for confidential documents

> **Status: design only. Not built.** Today the *private data vault* (passwords, cards, addresses) is encrypted. The *document
> index* is not: confidential documents are kept out of hosted models (labels, extractive answers, no remote embeddings; all
> tested), but their text sits in the ordinary SQLite index file, which is readable by anyone who can read the file.

## What "encrypted index" has to mean here
The owner asked that confidential documents be indexed in a separate, encrypted index, so that the shared plain index (read by the
Python app) holds only documents released for wider use. The index must stay searchable.

## Options

| Option | Protects | Cost and problems |
|---|---|---|
| **A. Whole-disk encryption** (FileVault, BitLocker, LUKS) | Everything, when the machine is off or locked | Nothing to build, and the first thing to recommend. Does not protect from other programs running as you, nor a copied file while you are logged in |
| **B. SQLCipher** (page-level encryption of the whole database) | The index file at rest, fully searchable, fuzzy search keeps working | Needs a crypto library built in: in `rusqlite` that is OpenSSL (vendored), which `deny.toml` bans today, adds a C build step on every platform (Perl on Windows), and about 2 MB. Reasonable, but a policy decision |
| **C. Seal the file between runs** (decrypt to a private temporary file on start, re-encrypt on exit) | The file when the app is closed | Plain text on disk while running; a crash leaves it behind. Weak |
| **D. Blind index** (encrypt each passage with an AEAD; index only keyed hashes of its words) | Text and words at rest, inside one file, searchable by exact word, no new C dependency | No typo tolerance on this index and no highlighted snippets from SQLite (the app highlights after decrypting). Leaks word-frequency patterns, not words. Most work to build: its own schema and search path |
| **E. In-memory database loaded from an encrypted blob** | Text at rest | Whole index in RAM; the second connection that fuzzy search uses cannot see it; rewrites the blob on every change |

## Recommendation
1. Tell users to turn on **A** (done in the docs once this ships).
2. Build **B (SQLCipher)** if the OpenSSL policy can be relaxed for one vendored static build: least new code, keeps every feature.
   Otherwise build **D**.
3. Either way: a separate file `confidential.db`, key derived from the same passphrase as the private data vault, created only when
   a document is labelled confidential *and* the user asks for encryption, searched together with the plain index, and results
   labelled by index so the routing rules still apply.

## Tests it must pass before anyone says it is encrypted
- A canary word indexed in a confidential document is not found by scanning the file bytes (text, words, path, title).
- A wrong passphrase opens nothing; a flipped byte is detected.
- Search results over both indexes equal the results over one combined plain index (same documents, same order within each).
- Access lists, labels and the answer routing behave identically for documents in either index.
- Locking removes the key from memory; nothing readable is written to temporary files.
- The Python app, pointed at the plain index, neither fails nor sees confidential documents.
