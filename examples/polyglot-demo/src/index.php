<?php
declare(strict_types=1);

function slugify(string $s): string {
    return strtolower(trim(preg_replace('/[^A-Za-z0-9]+/', '-', $s), '-'));
}

echo slugify("Hello World!"), PHP_EOL;
