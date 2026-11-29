import { readFileSync, writeFileSync } from 'node:fs';
const path='design/ui/index.html';let html=readFileSync(path,'utf8');
html=html.replace(/data-src="(\d\d[a-z]?-[^"]+\.html)"/g,'data-src="$1" loading="lazy"');
writeFileSync(path,html);
