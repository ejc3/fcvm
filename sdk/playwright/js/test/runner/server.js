require('node:http').createServer((request, answer) => {
  answer.setHeader('content-type', 'text/html');
  answer.end(`<h1>${request.url}</h1><button onclick="this.textContent='clicked'">go</button>`);
}).listen(Number(process.env.PORT), '127.0.0.1');
