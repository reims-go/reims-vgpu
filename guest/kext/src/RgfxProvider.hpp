// The three graphics apertures and the completion interrupt on PCI and Stela.
#ifndef RGFX_PROVIDER_HPP
#define RGFX_PROVIDER_HPP

#include <IOKit/IODeviceMemory.h>
#include <IOKit/IOService.h>

#if !defined(RGFX_HOSTED_ARM64)
#include <IOKit/pci/IOPCIDevice.h>
#endif

enum class RgfxAperture : unsigned { Registers, Region, Doorbells, Scanouts };

#if defined(RGFX_HOSTED_ARM64)
using RgfxProvider = IOService;

// Stela exposes the control half of BAR0 followed by the region and doorbell
// apertures as the AppleARMIODevice's three ordered `reg` entries.
constexpr unsigned kRgfxHostedRegisterBytes = 2048;
constexpr unsigned kRgfxHostedInterruptToken = kRgfxHostedRegisterBytes - sizeof(UInt32);
constexpr IOOptionBits kRgfxControlRingCache = kIOMapCopybackCache;

inline RgfxProvider *rgfxProvider(IOService *provider)
{
	return provider;
}

inline void rgfxEnableProvider(RgfxProvider *)
{
}

inline IODeviceMemory *rgfxProviderMemory(RgfxProvider *provider, RgfxAperture aperture)
{
	// Stela's AppleARMIODevice has three `reg` entries: there is no BAR 5 on it.
	if (aperture == RgfxAperture::Scanouts)
		return nullptr;
	constexpr IOByteCount lengths[] = {kRgfxHostedRegisterBytes, 1ull << 30, 4ull << 20};
	const unsigned index = static_cast<unsigned>(aperture);
	IODeviceMemory *memory = provider->getDeviceMemoryWithIndex(index);
	return memory && memory->getLength() == lengths[index] ? memory : nullptr;
}

inline IOMemoryMap *rgfxMapProviderMemory(RgfxProvider *provider, RgfxAperture aperture)
{
	IODeviceMemory *memory = rgfxProviderMemory(provider, aperture);
	return memory ? memory->map(kIOMapInhibitCache) : nullptr;
}

inline int rgfxCompletionInterrupt(RgfxProvider *provider)
{
	int type = 0;
	return provider->getInterruptType(0, &type) == kIOReturnSuccess ? 0 : -1;
}
#else
using RgfxProvider = IOPCIDevice;
constexpr IOOptionBits kRgfxControlRingCache = kIOMapCopybackCache;

inline RgfxProvider *rgfxProvider(IOService *provider)
{
	return OSDynamicCast(IOPCIDevice, provider);
}

inline void rgfxEnableProvider(RgfxProvider *provider)
{
	provider->setMemoryEnable(true);
	// The virtual member is available on macOS 11, where the replacement
	// setBusLeadEnable cannot be linked by name.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
	provider->setBusMasterEnable(true);
#pragma clang diagnostic pop
}

inline unsigned rgfxPciRegister(RgfxAperture aperture)
{
	constexpr unsigned registers[] = {
	    kIOPCIConfigBaseAddress0, kIOPCIConfigBaseAddress2, kIOPCIConfigBaseAddress4,
	    kIOPCIConfigBaseAddress5,
	};
	return registers[static_cast<unsigned>(aperture)];
}

inline IODeviceMemory *rgfxProviderMemory(RgfxProvider *provider, RgfxAperture aperture)
{
	return provider->getDeviceMemoryWithRegister(rgfxPciRegister(aperture));
}

inline IOMemoryMap *rgfxMapProviderMemory(RgfxProvider *provider, RgfxAperture aperture)
{
	return provider->mapDeviceMemoryWithRegister(rgfxPciRegister(aperture));
}

inline int rgfxCompletionInterrupt(RgfxProvider *provider)
{
	for (int index = 0;; index++) {
		int type = 0;
		if (provider->getInterruptType(index, &type) != kIOReturnSuccess)
			return -1;
		if (type & (kIOInterruptTypePCIMessaged | kIOInterruptTypePCIMessagedX))
			return index;
	}
}
#endif

#endif
