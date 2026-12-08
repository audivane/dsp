/*
    Audivane DSP virtual audio driver: kernel new and delete.

    Copyright (c) Microsoft Corporation. All rights reserved.
    Copyright (c) 2026 Triet.

    Derived from the ACX samples' Common/NewDelete.cpp. Licensed under the
    Microsoft Public License (MS-PL), see LICENSE in windows/driver/.

    THIS CODE AND INFORMATION IS PROVIDED "AS IS" WITHOUT WARRANTY OF ANY
    KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
    IMPLIED WARRANTIES OF MERCHANTABILITY AND/OR FITNESS FOR A PARTICULAR
    PURPOSE.
*/

#include "driver.h"

PVOID operator new(size_t size, POOL_FLAGS flags, ULONG tag)
{
    // ExAllocatePool2 zeroes the allocation unless asked not to.
    return ExAllocatePool2(flags, size, tag);
}

void __cdecl operator delete(PVOID buffer)
{
    if (buffer != nullptr) {
        ExFreePool(buffer);
    }
}

void __cdecl operator delete(PVOID buffer, size_t size)
{
    UNREFERENCED_PARAMETER(size);
    if (buffer != nullptr) {
        ExFreePool(buffer);
    }
}
