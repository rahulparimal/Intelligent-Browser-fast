import random,sys,html
R=random.Random(5);out=sys.argv[1]
W="wireless compact steel cotton outdoor classic premium travel kitchen desk garden folding portable leather bamboo ceramic smart vintage slim heavy duty waterproof".split()
N="headphones backpack kettle lamp chair jacket bottle keyboard blender tent watch notebook speaker mug blanket charger camera drill mat stand".split()
nav=lambda n,p:"".join(f'<li><a href="/{p}/{i}">{R.choice(W).title()} {R.choice(N)}</a></li>' for i in range(n))
head=lambda t:f'<!doctype html><html><head><title>{t}</title><style>body{{font:14px sans-serif;margin:0}}header ul,footer ul{{display:flex;flex-wrap:wrap;gap:8px;list-style:none}}.layout{{display:flex}}aside{{width:220px}}main{{flex:1}}.grid{{display:grid;grid-template-columns:repeat(4,1fr);gap:8px}}</style></head><body>'
def shop():
  b=head("Northwind Shop: search results")+f'<header><a href="/">Northwind</a><form><input id="q" type="search" aria-label="Search products" placeholder="Search"><button type="button" id="s">Search</button></form><a href="/cart" id="cart">Cart (0)</a><a href="/acct">Account</a><nav><ul>{nav(40,"c")}</ul></nav></header><div class="layout"><aside><h2>Filters</h2>'
  for g in ["Brand","Colour","Price","Rating","Delivery"]:
    b+=f'<h3>{g}</h3>'+"".join(f'<div><label><input type="checkbox"> {R.choice(W).title()} {i+1} ({R.randrange(5,400)})</label></div>' for i in range(6))
  b+='</aside><main><h1>1,284 results</h1><label>Sort by <select id="sort"><option>Relevance</option><option>Price: low to high</option><option>Newest</option></select></label><div class="grid">'
  for i in range(60):
    n=f"{R.choice(W).title()} {R.choice(W)} {R.choice(N)} {R.randrange(100,999)}"
    b+=f'<div><a href="/item/{i}"><img alt="{n}" src="data:," width=120 height=90></a><h3><a href="/item/{i}">{n}</a></h3>'
    if R.random()<.35:b+='<span>Bestseller</span>'
    b+=f'<p>{R.randrange(3,5)}.{R.randrange(0,9)} out of 5 stars ({R.randrange(9,9000)})</p><p>${R.randrange(9,400)}.{R.randrange(10,99)}</p>'
    if R.random()<.4:b+=f'<p>Free delivery <b>{R.choice(["Mon","Tue","Wed"])}, {R.randrange(1,28)} Jan</b></p>'
    b+=f'<button onclick="document.getElementById(\'cart\').textContent=\'Cart (1)\'">Add to cart</button></div>'
  return b+f'</div></main></div><footer><ul>{nav(60,"f")}</ul></footer></body></html>'
def inbox():
  b=head("Inbox (50) - Mail")+f'<header><input type="search" aria-label="Search mail"><button>Compose</button><button id="arch" onclick="document.querySelectorAll(\'.r\').forEach(r=>{{if(r.querySelector(\'input\').checked)r.remove()}})">Archive</button><button>Mark as read</button></header><div class="layout"><aside><ul>'+"".join(f'<li><a href="#{x}">{x}</a></li>' for x in ["Inbox","Starred","Snoozed","Sent","Drafts","Spam","Bin","Work","Travel","Receipts"])+'</ul></aside><main>'
  P="Ana Ruiz,Ben Cole,Chen Wei,Dana Fox,Eli Stone,Farah Aziz,Gus Hall,Hana Sato".split(",")
  S="Invoice {} for November|Team offsite agenda {}|Your order {} has shipped|Re: contract draft {}|Weekly report {}|Password policy change {}|Lunch on Friday? {}|Travel booking {}".split("|")
  for i in range(50):
    p=R.choice(P);s=R.choice(S).format(R.randrange(1000,9999))
    b+=f'<div class="r"><input type="checkbox" aria-label="Select {s}"><button aria-label="Star {s}">*</button><span>{p}</span> <a href="/m/{i}">{s}</a>{"<span>Attachment</span>" if R.random()<.3 else ""} <span>{R.randrange(1,28)} Dec</span></div>'
  return b+'</main></div></body></html>'
def news():
  b=head("The Daily Ledger")+f'<header><h1>The Daily Ledger</h1><nav><ul>{nav(24,"s")}</ul></nav></header><main>'
  for i in range(70):
    t=" ".join(R.choice(W+N) for _ in range(9)).capitalize()
    b+=f'<article><{"h2" if i%5 else "h1"}><a href="/n/{i}">{t}</a></{"h2" if i%5 else "h1"}>'
    if i%3: b+=f'<p>{" ".join(R.choice(W+N) for _ in range(28)).capitalize()}.</p>'
    if i%4==0: b+=f'<img alt="{R.choice(N)} on a table" src="data:," width=200 height=120>'
    b+=f'<span>{R.randrange(1,23)} hours ago</span>{"<a href=/c>"+str(R.randrange(2,200))+" comments</a>" if i%2 else ""}</article>'
  return b+f'</main><footer><ul>{nav(50,"f")}</ul></footer></body></html>'
def dash():
  b=head("Operations dashboard")+f'<header><nav><ul>{nav(14,"d")}</ul></nav></header><div class="layout"><aside>'+"".join(f'<label>Filter {i} <select><option>All</option><option>Open</option><option>Closed</option></select></label>' for i in range(8))+'</aside><main><h1>Operations</h1>'
  for t in range(8):
    b+=f'<h2>Panel {t}</h2><button>Export panel {t}</button><table><tr>'+"".join(f"<th>{c}</th>" for c in ["Region","Owner","Open","Closed","SLA"])+"</tr>"+"".join(f'<tr><td>{R.choice(W)}</td><td>{R.choice(N)}</td><td>{R.randrange(900)}</td><td>{R.randrange(900)}</td><td>{R.randrange(70,100)}%</td></tr>' for _ in range(12))+"</table>"
  return b+"</main></div></body></html>"
for n,f in dict(shop=shop,inbox=inbox,news=news,dash=dash).items(): open(f"{out}/{n}.html","w").write(f())
