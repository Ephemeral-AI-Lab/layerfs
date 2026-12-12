# X posts for LayerFS 2.0

> **Status:** Release candidate for LayerFS 2.0.0. Drafts, not yet posted.

Four posts, each in English and Chinese, published from two accounts: one
posts English, the other Chinese.

## Posting order

The two accounts alternate, one post at a time. Each language is one thread:
posts 2 to 4 reply to post 1 in the same language.

1. English account: en 1, with the 2.0 film.
2. Chinese account: zh 1, quoting en 1, and reposts en 1.
3. English account: en 2, a reply to en 1.
4. Chinese account: zh 2, a reply to zh 1.
5. English account: en 3, with the four English images.
6. Chinese account: zh 3, with the four Chinese images.
7. English account: en 4, a reply to en 1.
8. Chinese account: zh 4, a reply to zh 1.

The English account reposts each Chinese post (zh 2 to zh 4) after it goes out.

```mermaid
flowchart LR
  subgraph EN["English account"]
    en1["1. en 1 + film"] -.- en2["3. en 2"] -.- en3["5. en 3 + images"] -.- en4["7. en 4"]
  end
  subgraph ZH["Chinese account"]
    zh1["2. zh 1, quotes en 1"] -.- zh2["4. zh 2"] -.- zh3["6. zh 3 + images"] -.- zh4["8. zh 4"]
  end
  en1 --> zh1 --> en2 --> zh2 --> en3 --> zh3 --> en4 --> zh4
```

Solid arrows are the posting order; dotted lines join posts in the same thread.

## Posts

| # | Post | English | Chinese |
| --- | --- | --- | --- |
| 1 | The release, with the 2.0 film | [1-release-en.md](1-release-en.md) | [1-release-zh.md](1-release-zh.md) |
| 2 | LayerFS in LayerFS since December 2 | [2-layerfs-in-layerfs-en.md](2-layerfs-in-layerfs-en.md) | [2-layerfs-in-layerfs-zh.md](2-layerfs-in-layerfs-zh.md) |
| 3 | The 2.0 benchmarks | [3-benchmarks-en.md](3-benchmarks-en.md) | [3-benchmarks-zh.md](3-benchmarks-zh.md) |
| 4 | Quarry v4, eleven agents build a SQL engine | [4-quarry-v4-en.md](4-quarry-v4-en.md) | [4-quarry-v4-zh.md](4-quarry-v4-zh.md) |

The sources of every number are in the English file of each post, or in the
use-case record it links to.

Posts 2 to 4 carry the repository link, github.com/Ephemeral-AI-Lab/layerfs,
in their second paragraph, so it shows before X folds the post at "Show more".
Post 1 has it at its end.

Images are in [assets/](assets/), named `<post>-<n>-<name>-<language>.png`;
the post file lists which to attach.
