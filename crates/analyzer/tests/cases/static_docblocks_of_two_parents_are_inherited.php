<?php

declare(strict_types=1);

interface StaticDocblockContract
{
    /** @return static */
    public static function make();

    /** @return static|null */
    public function next();
}

abstract class StaticDocblockBase
{
    /** @return static */
    abstract public static function make();

    /** @return static|null */
    abstract public function next();
}

final class StaticDocblockChild extends StaticDocblockBase implements StaticDocblockContract
{
    public static function make()
    {
        return new self();
    }

    public function next()
    {
        return null;
    }

    public function run(): int
    {
        return 1;
    }
}

function static_docblock_is_inherited(StaticDocblockChild $child): int
{
    return StaticDocblockChild::make()->run() + ($child->next()?->run() ?? 0);
}
