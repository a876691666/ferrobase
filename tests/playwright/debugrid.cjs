const { chromium } = require('@playwright/test');
(async()=>{
 const b=await chromium.launch({executablePath:process.env.CHROMIUM_PATH,headless:true}); const p=await b.newPage();
 await p.goto('http://127.0.0.1:18155/_/'); await p.locator('#login_identity').fill('su@example.com'); await p.locator('#login_pass').fill('pass12345'); await p.getByRole('button',{name:'Login',exact:true}).click(); await p.locator('.app-main-nav').waitFor();
 await p.goto('http://127.0.0.1:18155/_/#/logs'); await p.locator('.logs-table').waitFor(); await p.waitForTimeout(1500);
 console.log(await p.evaluate(()=>{const tr=document.querySelector('.logs-table tbody tr'); return {rid:tr.rid, attr:tr.getAttribute('rid'), attrs:[...tr.attributes].map(a=>a.name), html:tr.outerHTML.slice(0,200)}}));
 await b.close();
})();
