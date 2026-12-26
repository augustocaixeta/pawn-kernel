# Pawn Kernel

<a href="README.md"><img src=".github/languages/en-other.svg" alt="English"></a> <img src=".github/languages/pt-BR-current.svg" alt="Português">

> [!IMPORTANT]
> Ele precisa do servidor open.mp de **64 bits**, para Windows ou Linux, com plugins e
> componentes também de 64 bits. Esse servidor ainda não tem um release. Ele vem das
> [compilações automáticas do open.mp][openmp], nos arquivos `open.mp-win-x64` e
> `open.mp-linux-x86_64`, e o GitHub pede uma conta para baixar.

Um componente para o open.mp que roda seus scripts Pawn em código de máquina. Os
scripts, o compilador e os includes continuam os mesmos. Você só copia um arquivo para
o servidor.

## Para que serve

Ele serve para gamemodes que fazem trabalho pesado no próprio código. O servidor faz uma
coisa de cada vez: enquanto um script trabalha, todo o resto espera. Com menos espera,
cabem mais jogadores, timers mais curtos e sistemas que antes pediriam um plugin.

<p><picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/charts/core-pt-BR-dark.svg">
  <img src=".github/charts/core-pt-BR-light.svg" alt="Uso de um núcleo do processador, com o mesmo trabalho 30 vezes por segundo: 41% no interpretador, 8,4% com o PawnJIT, 1,3% com o Pawn Kernel.">
</picture></p>

Em 100% o servidor não dá mais conta. O trabalho são as cinco tarefas [medidas mais
abaixo](#tempos-medidos). Uma rodada delas leva 13,7 ms no interpretador, 2,2 ms com o
[PawnJIT][pawnjit] e 0,3 ms com o Pawn Kernel.

## Onde ele age

Ele age no que o script faz sozinho. Este aqui sugere o comando certo para quem digitou
errado:

```pawn
public OnPlayerCommandText(playerid, cmdtext[]) {
    new command = suggestCommand(cmdtext);
    if (command == -1) {
        return 0;
    }
    new message[64];
    format(message, sizeof(message), "Unknown command. Did you mean %s?", COMMANDS[command]);
    SendClientMessage(playerid, -1, message);
    return 1;
}
```

A `suggestCommand` compara o texto com 40 comandos, letra por letra. Esse trabalho é do
script, e cai de 413 para 6,6 µs. A `format` e a `SendClientMessage` são natives: quem
trabalha é o servidor, no mesmo tempo de antes.

| No seu script                                                     | Com o Pawn Kernel                            |
| ----------------------------------------------------------------- | -------------------------------------------- |
| Loops, arrays, `Float:`, suas funções, texto lido letra por letra | Código de máquina                            |
| Natives: `SetPlayerPos`, `format`, textdraws, queries, arquivos   | O mesmo tempo de antes                       |
| `OnGameModeInit` e o primeiro segundo do servidor                 | Interpretador, enquanto o código é compilado |

## Tempos medidos

<p><picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/charts/tasks-pt-BR-dark.svg">
  <img src=".github/charts/tasks-pt-BR-light.svg" alt="Tempo de cada tarefa no interpretador, com o PawnJIT e com o Pawn Kernel. Primos até 50.000: 6.423, 549 e 90 µs. 10.000 pontos girados: 3.191, 1.096 e 16 µs. Torre de Hanói com 15 discos: 3.664, 420 e 177 µs. Um comando digitado errado: 413, 102 e 6,6 µs. 100 textos com format: 12,9, 9,4 e 6,3 µs.">
</picture></p>

- Cada tempo é o do meio entre três execuções no open.mp 1.6.7 oficial, sempre no mesmo
  computador.
- O PawnJIT só existe para o servidor de 32 bits, então ele rodou lá. O interpretador
  leva quase o mesmo tempo nos dois servidores.
- O script foi compilado com as opções padrão do editor Qawno, que incluem
  informações de depuração. Sem elas (`-d0`), uma rodada leva 7,7 ms no interpretador,
  1,7 ms com o PawnJIT e os mesmos 0,3 ms com o Pawn Kernel.

O [benchmark.pwn](benchmark/benchmark.pwn) mostra esses tempos no seu próprio servidor.
Depois ele repete as tarefas 30 vezes por segundo, para você comparar o uso do
processador com e sem o arquivo.

## Instalação

1. Baixe o pacote em [Releases][releases].
2. Copie o `PawnKernel.dll`, ou o `PawnKernel.so` no Linux, para a pasta `components` do
   servidor.
3. Ligue o servidor. Ele mostra uma linha para cada script:

   ```
   [Pawn Kernel] 13 functions (13 optimized), 8 KB in 5 ms
   ```

O servidor não espera o código compilado. O interpretador roda os scripts até ele ficar
pronto, pouco mais de um segundo depois em um gamemode com 5.000 funções. Para voltar
atrás, apague o arquivo.

## Limites

- O servidor de 64 bits pode cair ao abrir um script que usa menos de 32 KB de memória,
  com ou sem o Pawn Kernel. `#pragma dynamic 8192` nos scripts pequenos evita isso.
- No Linux ele precisa da glibc 2.31 ou mais nova, como no Ubuntu 20.04 e no Debian 11.
- Profilers que acompanham o script linha por linha não enxergam as funções compiladas.
- O Pawn Kernel não recusa um endereço na memória sem uso entre o heap e a pilha. O
  interpretador recusa.
- Bibliotecas de hook mudam o código do script com ele rodando, e o Pawn Kernel
  acompanha. Uma função que muda enquanto está rodando ainda pode terminar com o código
  antigo. A próxima chamada já usa o novo.

## Como funciona

O Pawn Kernel lê cada função do script carregado e a compila com o
[Cranelift][cranelift], de um destes dois jeitos:

- **Otimizado**, para o código que o compilador Pawn escreve. As variáveis ficam em
  registradores, os argumentos passam direto e as funções pequenas viram parte de quem
  as chama.
- **Básico**, para funções com assembly escrito à mão (`#emit`, `__emit`) que mexe na
  pilha. Mais lento que o otimizado, ele deixa tudo exatamente onde o interpretador
  deixaria. As funções que chamam essas continuam otimizadas, e só escrevem as variáveis
  na pilha durante a chamada.

O código que um script altera, ou em que ele entra por um ponto inesperado, fica no
início sem código de máquina. Ele roda uma instrução por vez enquanto outra thread o
compila. Suas callbacks só esperam o compilador depois de 50.000 instruções da mesma
função.

Funções que dormem ou param o script continuam no interpretador. Os erros não mudam: um
índice inválido, um endereço errado ou uma pilha cheia encerram a chamada como sempre. Um
depurador encontra a linha do erro, as funções que levaram até ela e os valores das
variáveis, se o script tem informações de depuração.

Os testes que vêm com o [YSI][ysi] mostram o mesmo que no interpretador, com o código
deles compilado desde o início: 1.124 testes com 2,3 milhões de verificações.

## Compilar o projeto

Com o Rust 1.98 ou mais novo instalado, e as ferramentas de C++ do Visual Studio no
Windows ou o GCC no Linux:

```
cargo test
cargo build --release
```

Copie o `target/release/pawn_kernel.dll` para a pasta `components` com o nome
`PawnKernel.dll`. No Linux o arquivo é o `libpawn_kernel.so`, e o nome lá é
`PawnKernel.so`. O servidor não precisa das ferramentas.

## Licença

[MIT](LICENSE). O Cranelift é da [Bytecode Alliance][cranelift] e tem a própria licença,
a Apache-2.0 com a exceção do LLVM.

[releases]: https://github.com/augustocaixeta/pawn-kernel/releases
[openmp]: https://github.com/openmultiplayer/open.mp/actions/workflows/build.yml
[pawnjit]: https://github.com/1therealcloud/PawnJIT
[cranelift]: https://github.com/bytecodealliance/wasmtime/tree/main/cranelift
[ysi]: https://github.com/pawn-lang/YSI-Includes
