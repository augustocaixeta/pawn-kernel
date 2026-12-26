#include <open.mp>

const PRIME_LIMIT = 50000;
const POINT_COUNT = 10000;
const DISC_COUNT = 15;
const TEXT_COUNT = 100;
const COMMAND_SIZE = 16;
const MAX_TYPOS = 2;

const SAMPLE_MS = 500;
const WARMUP_MS = 10000;
const REPEAT_MS = 33;

forward findPrimes();
forward rotatePoints();
forward solveHanoi();
forward findCommand();
forward formatTexts();
forward showTimes();
forward runTasks();

new const TASKS[][] = {
    "findPrimes",
    "rotatePoints",
    "solveHanoi",
    "findCommand",
    "formatTexts"
};

new const LABELS[][] = {
    "Primes up to 50,000",
    "10,000 points rotated",
    "Tower of Hanoi with 15 discs",
    "A mistyped command, among 40",
    "100 texts with format"
};

new const COMMANDS[][COMMAND_SIZE] = {
    "/accept", "/admins", "/animations", "/balance", "/buy",
    "/call", "/cancel", "/clothes", "/decline", "/deposit",
    "/describe", "/doors", "/drop", "/engine", "/exit",
    "/fuel", "/give", "/help", "/hood", "/invite",
    "/jobs", "/licenses", "/lights", "/lock", "/pay",
    "/phone", "/quit", "/radio", "/refuel", "/repair",
    "/report", "/rules", "/sell", "/stats", "/taxi",
    "/time", "/transfer", "/trunk", "/vehicle", "/withdraw"
};

new bool:composite[PRIME_LIMIT];
new Float:points[POINT_COUNT][2];
new Float:firstTimes[sizeof(TASKS)];

public findPrimes() {
    for (new i = 0; i < PRIME_LIMIT; i++) {
        composite[i] = false;
    }
    for (new i = 2; i * i < PRIME_LIMIT; i++) {
        if (composite[i]) {
            continue;
        }
        for (new j = i * i; j < PRIME_LIMIT; j += i) {
            composite[j] = true;
        }
    }
}

public rotatePoints() {
    new Float:sine = floatsin(1.0, degrees);
    new Float:cosine = floatcos(1.0, degrees);
    for (new i = 0; i < POINT_COUNT; i++) {
        new Float:x = points[i][0];
        new Float:y = points[i][1];
        points[i][0] = x * cosine - y * sine;
        points[i][1] = x * sine + y * cosine;
    }
}

moveDiscs(count, from, to, via) {
    if (count == 0) {
        return 0;
    }
    return moveDiscs(count - 1, from, via, to) + 1 + moveDiscs(count - 1, via, to, from);
}

public solveHanoi() {
    return moveDiscs(DISC_COUNT, 0, 1, 2);
}

levenshtein(const typed[], const command[]) {
    new row[COMMAND_SIZE];
    for (new i = 0; i < COMMAND_SIZE; i++) {
        row[i] = i;
    }
    for (new i = 0; typed[i] > ' '; i++) {
        new diagonal = i;
        row[0] = i + 1;
        for (new j = 0; command[j] != EOS; j++) {
            new replaced = diagonal + _:(typed[i] != command[j]);
            diagonal = row[j + 1];
            row[j + 1] = min(replaced, min(row[j], diagonal) + 1);
        }
    }
    return row[strlen(command)];
}

suggestCommand(const typed[]) {
    new best = -1;
    new fewest = MAX_TYPOS + 1;
    for (new i = 0; i < sizeof(COMMANDS); i++) {
        new typos = levenshtein(typed, COMMANDS[i]);
        if (typos < fewest) {
            fewest = typos;
            best = i;
        }
    }
    return best;
}

public findCommand() {
    return suggestCommand("/vehicel");
}

public formatTexts() {
    new text[64];
    for (new i = 0; i < TEXT_COUNT; i++) {
        format(text, sizeof(text), "Text %d of %d", i + 1, TEXT_COUNT);
    }
}

Float:averageMicroseconds(const task[]) {
    new calls = 0;
    new elapsed = 0;
    new start = GetTickCount();
    while (elapsed < SAMPLE_MS) {
        CallLocalFunction(task);
        elapsed = GetTickCount() - start;
        calls++;
    }
    return float(elapsed) * 1000.0 / float(calls);
}

main() {
    for (new i = 0; i < POINT_COUNT; i++) {
        points[i][0] = float(i);
    }
    for (new i = 0; i < sizeof(TASKS); i++) {
        firstTimes[i] = averageMicroseconds(TASKS[i]);
    }
    SetTimer("showTimes", WARMUP_MS, false);
}

public showTimes() {
    print("   At first          Now");
    for (new i = 0; i < sizeof(TASKS); i++) {
        new Float:first = firstTimes[i];
        new Float:now = averageMicroseconds(TASKS[i]);
        printf("%8.1f us  %8.1f us  %5.1fx  %s", first, now, first / now, LABELS[i]);
    }
    print("Repeating them 30 times a second.");
    SetTimer("runTasks", REPEAT_MS, true);
}

public runTasks() {
    for (new i = 0; i < sizeof(TASKS); i++) {
        CallLocalFunction(TASKS[i]);
    }
}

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
