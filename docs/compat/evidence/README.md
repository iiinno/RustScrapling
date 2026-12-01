# Evidence fragments

`EVIDENCE.json`に追記する代わりに、作業ブランチごとに`<unit>.json`(`{"entries": [...]}`)を置く。`oracle/check_evidence.py`が合算して検査し、`EVIDENCE.md`を生成する。同じidを2つのファイルに書くと重複エラーになる。
